use crate::events::{ActionOutcome, ActionRequest};
use crate::guard_types::GuardedText;
use crate::ids::UtteranceId;
use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Embedded SQLite (`WAL + FTS5`) persistence engine (`SPEC-00`, `REQ-ARCH-04`).
///
/// Only accepts `&GuardedText` for transcript storage, ensuring unredacted speech
/// can never be written to disk (`REQ-GRD-01`).
#[derive(Clone)]
pub struct MimirStore {
    conn: Arc<Mutex<Connection>>,
}

#[derive(Clone, Debug)]
pub struct StoredAudioSegment {
    pub utterance_id: String,
    pub path: Option<PathBuf>,
    pub started_at_ms: i64,
    pub duration_ms: u32,
    pub scrubbed: bool,
}

#[derive(Clone, Debug)]
pub struct AuditLogEntry {
    pub id: i64,
    pub created_at_ms: i64,
    pub action_kind: String,
    pub target: String,
    pub policy_decision: String,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct ObsidianChunkHit {
    pub note_id: String,
    pub vault_name: String,
    pub rel_path: String,
    pub full_path: PathBuf,
    pub title: String,
    pub snippet: String,
    pub updated_at_ms: i64,
    pub bm25_rank: f64,
}

/// A compacted conversation episode produced by rolling cold-horizon compaction
/// of the brain's sliding window (`SPEC-04` §4, `REQ-BRN-06`).
///
/// `summary` was guarded `GuardedText` at insert time; it is returned as plain
/// `String` because the redaction chokepoint is enforced at write time
/// (`REQ-GRD-01`) and the stored text is already sanitized.
#[derive(Clone, Debug)]
pub struct StoredEpisode {
    pub id: i64,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub summary: String,
    pub entities: Vec<String>,
}

/// A persisted finalized utterance read back from `mimir.db` (already sanitized
/// through `SpeechGuard` at write time, `REQ-GRD-01`).
#[derive(Clone, Debug)]
pub struct StoredUtterance {
    pub utterance_id: String,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub guarded_text: String,
    pub engine_id: String,
    pub addressing_class: Option<String>,
}

impl MimirStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening SQLite DB at {}", path.display()))?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        store.migrate()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> Result<()> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS audio_segments (
                utterance_id TEXT PRIMARY KEY,
                file_path TEXT,
                started_at_ms INTEGER NOT NULL,
                ended_at_ms INTEGER NOT NULL,
                duration_ms INTEGER NOT NULL,
                scrubbed INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS utterances (
                utterance_id TEXT PRIMARY KEY,
                started_at_ms INTEGER NOT NULL,
                ended_at_ms INTEGER NOT NULL,
                guarded_text TEXT NOT NULL,
                has_redactions INTEGER NOT NULL DEFAULT 0,
                engine_id TEXT NOT NULL,
                addressing_class TEXT
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS utterances_fts USING fts5(
                utterance_id UNINDEXED,
                guarded_text
            );

            CREATE TABLE IF NOT EXISTS action_audit_log (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                created_at_ms INTEGER NOT NULL,
                utterance_id TEXT,
                action_kind TEXT NOT NULL,
                target TEXT NOT NULL,
                policy_decision TEXT NOT NULL,
                detail TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS obsidian_notes (
                note_id TEXT PRIMARY KEY,
                vault_name TEXT NOT NULL,
                rel_path TEXT NOT NULL,
                full_path TEXT NOT NULL,
                title TEXT NOT NULL,
                tags TEXT NOT NULL,
                body TEXT NOT NULL,
                content_hash TEXT NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS obsidian_chunks_fts USING fts5(
                note_id UNINDEXED,
                title,
                tags,
                body
            );

            CREATE TABLE IF NOT EXISTS episodes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at_ms INTEGER NOT NULL,
                ended_at_ms INTEGER NOT NULL,
                summary TEXT NOT NULL,
                entities_json TEXT NOT NULL DEFAULT '[]'
            );
            "#,
        )?;
        Ok(())
    }

    pub fn record_audio_segment(
        &self,
        utterance_id: &UtteranceId,
        file_path: Option<&Path>,
        started_at_ms: i64,
        ended_at_ms: i64,
        duration_ms: u32,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let path_str = file_path.map(|p| p.to_string_lossy().into_owned());
        conn.execute(
            "INSERT OR REPLACE INTO audio_segments (utterance_id, file_path, started_at_ms, ended_at_ms, duration_ms, scrubbed)
             VALUES (?1, ?2, ?3, ?4, ?5, 0)",
            params![utterance_id.as_str(), path_str, started_at_ms, ended_at_ms, duration_ms],
        )?;
        Ok(())
    }

    pub fn mark_audio_segment_scrubbed(
        &self,
        utterance_id: &UtteranceId,
    ) -> Result<Option<PathBuf>> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let existing: Option<Option<String>> = conn
            .query_row(
                "SELECT file_path FROM audio_segments WHERE utterance_id = ?1",
                params![utterance_id.as_str()],
                |row| row.get(0),
            )
            .ok();

        conn.execute(
            "UPDATE audio_segments SET file_path = NULL, scrubbed = 1 WHERE utterance_id = ?1",
            params![utterance_id.as_str()],
        )?;

        Ok(existing.flatten().map(PathBuf::from))
    }

    pub fn get_audio_segment(&self, utterance_id: &UtteranceId) -> Result<Option<StoredAudioSegment>> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT utterance_id, file_path, started_at_ms, duration_ms, scrubbed
             FROM audio_segments WHERE utterance_id = ?1",
        )?;
        let mut rows = stmt.query(params![utterance_id.as_str()])?;
        if let Some(row) = rows.next()? {
            let path_opt: Option<String> = row.get(1)?;
            let scrubbed_i: i64 = row.get(4)?;
            Ok(Some(StoredAudioSegment {
                utterance_id: row.get(0)?,
                path: path_opt.map(PathBuf::from),
                started_at_ms: row.get(2)?,
                duration_ms: row.get(3)?,
                scrubbed: scrubbed_i != 0,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn expired_audio_segments(&self, cutoff_ms: i64) -> Result<Vec<(String, PathBuf)>> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT utterance_id, file_path FROM audio_segments
             WHERE started_at_ms < ?1 AND file_path IS NOT NULL AND scrubbed = 0",
        )?;
        let rows = stmt.query_map(params![cutoff_ms], |r| {
            let id: String = r.get(0)?;
            let path: String = r.get(1)?;
            Ok((id, PathBuf::from(path)))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn remove_audio_segment_row(&self, utterance_id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "DELETE FROM audio_segments WHERE utterance_id = ?1",
            params![utterance_id],
        )?;
        Ok(())
    }

    pub fn record_utterance(
        &self,
        utterance_id: &UtteranceId,
        started_at_ms: i64,
        ended_at_ms: i64,
        text: &GuardedText,
        engine_id: &str,
        addressing_class: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT OR REPLACE INTO utterances
             (utterance_id, started_at_ms, ended_at_ms, guarded_text, has_redactions, engine_id, addressing_class)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                utterance_id.as_str(),
                started_at_ms,
                ended_at_ms,
                text.as_str(),
                i32::from(text.has_redactions()),
                engine_id,
                addressing_class,
            ],
        )?;
        conn.execute(
            "DELETE FROM utterances_fts WHERE utterance_id = ?1",
            params![utterance_id.as_str()],
        )?;
        conn.execute(
            "INSERT INTO utterances_fts (utterance_id, guarded_text) VALUES (?1, ?2)",
            params![utterance_id.as_str(), text.as_str()],
        )?;
        Ok(())
    }

    pub fn append_action_audit(
        &self,
        created_at_ms: i64,
        utterance_id: Option<&UtteranceId>,
        request: &ActionRequest,
        outcome: &ActionOutcome,
    ) -> Result<()> {
        let (kind, target) = match request {
            ActionRequest::OpenUrl { url, .. } => ("OpenUrl", url.clone()),
            ActionRequest::OpenFile { path, .. } => {
                ("OpenFile", path.to_string_lossy().into_owned())
            }
            ActionRequest::AskUser(prompt) => ("AskUser", prompt.title.clone()),
        };
        let (decision, detail) = match outcome {
            ActionOutcome::Executed { detail } => ("Executed", detail.clone()),
            ActionOutcome::AwaitingUserPrompt { prompt_id } => {
                ("AwaitingUserPrompt", prompt_id.to_string())
            }
            ActionOutcome::DeniedByPolicy { reason } => ("DeniedByPolicy", reason.clone()),
            ActionOutcome::Failed { error } => ("Failed", error.clone()),
        };

        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT INTO action_audit_log (created_at_ms, utterance_id, action_kind, target, policy_decision, detail)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                created_at_ms,
                utterance_id.map(|u| u.as_str()),
                kind,
                target,
                decision,
                detail,
            ],
        )?;
        Ok(())
    }

    pub fn list_action_audits(&self) -> Result<Vec<AuditLogEntry>> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, created_at_ms, action_kind, target, policy_decision, detail
             FROM action_audit_log ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(AuditLogEntry {
                id: r.get(0)?,
                created_at_ms: r.get(1)?,
                action_kind: r.get(2)?,
                target: r.get(3)?,
                policy_decision: r.get(4)?,
                detail: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_obsidian_note(
        &self,
        note_id: &str,
        vault_name: &str,
        rel_path: &str,
        full_path: &Path,
        title: &str,
        tags: &str,
        body: &str,
        content_hash: &str,
        updated_at_ms: i64,
    ) -> Result<bool> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let existing_hash: Option<String> = conn
            .query_row(
                "SELECT content_hash FROM obsidian_notes WHERE note_id = ?1",
                params![note_id],
                |r| r.get(0),
            )
            .ok();
        if existing_hash.as_deref() == Some(content_hash) {
            return Ok(false);
        }

        conn.execute(
            "INSERT OR REPLACE INTO obsidian_notes
             (note_id, vault_name, rel_path, full_path, title, tags, body, content_hash, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                note_id,
                vault_name,
                rel_path,
                full_path.to_string_lossy().as_ref(),
                title,
                tags,
                body,
                content_hash,
                updated_at_ms,
            ],
        )?;
        conn.execute(
            "DELETE FROM obsidian_chunks_fts WHERE note_id = ?1",
            params![note_id],
        )?;
        conn.execute(
            "INSERT INTO obsidian_chunks_fts (note_id, title, tags, body) VALUES (?1, ?2, ?3, ?4)",
            params![note_id, title, tags, body],
        )?;
        Ok(true)
    }

    pub fn search_obsidian_fts(&self, raw_query: &str, limit: usize) -> Result<Vec<ObsidianChunkHit>> {
        let terms: Vec<String> = raw_query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| t.len() >= 2)
            .take(8)
            .map(|t| format!("\"{}\"*", t.to_lowercase()))
            .collect();
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let fts_expr = terms.join(" OR ");

        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT n.note_id, n.vault_name, n.rel_path, n.full_path, n.title,
                    snippet(obsidian_chunks_fts, 3, '', '', ' … ', 32) AS snip,
                    n.updated_at_ms, bm25(obsidian_chunks_fts, 5.0, 3.0, 1.0) AS score
             FROM obsidian_chunks_fts
             JOIN obsidian_notes n ON n.note_id = obsidian_chunks_fts.note_id
             WHERE obsidian_chunks_fts MATCH ?1
             ORDER BY score ASC, n.updated_at_ms DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![fts_expr, limit as i64], |r| {
            let full_path_s: String = r.get(3)?;
            Ok(ObsidianChunkHit {
                note_id: r.get(0)?,
                vault_name: r.get(1)?,
                rel_path: r.get(2)?,
                full_path: PathBuf::from(full_path_s),
                title: r.get(4)?,
                snippet: r.get(5)?,
                updated_at_ms: r.get(6)?,
                bm25_rank: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Persists a compacted cold-horizon episode (`SPEC-04` §4, `REQ-BRN-06`).
    ///
    /// The summary MUST arrive as opaque `GuardedText` produced by `mimir-guard`
    /// so unredacted speech can never be written to disk (`REQ-GRD-01`).
    pub fn record_episode(
        &self,
        started_at_ms: i64,
        ended_at_ms: i64,
        summary: &GuardedText,
        entities: &[String],
    ) -> Result<()> {
        let entities_json =
            serde_json::to_string(entities).context("serializing episode entities_json")?;
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT INTO episodes (started_at_ms, ended_at_ms, summary, entities_json)
             VALUES (?1, ?2, ?3, ?4)",
            params![started_at_ms, ended_at_ms, summary.as_str(), entities_json],
        )?;
        Ok(())
    }

    /// Returns the `limit` most recently ended compacted episodes, newest first
    /// (`SPEC-04` §4, `REQ-BRN-06`).
    pub fn recent_episodes(&self, limit: usize) -> Result<Vec<StoredEpisode>> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, started_at_ms, ended_at_ms, summary, entities_json
             FROM episodes
             ORDER BY ended_at_ms DESC, id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            let entities_json: String = r.get(4)?;
            let entities: Vec<String> = serde_json::from_str(&entities_json).unwrap_or_default();
            Ok(StoredEpisode {
                id: r.get(0)?,
                started_at_ms: r.get(1)?,
                ended_at_ms: r.get(2)?,
                summary: r.get(3)?,
                entities,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Returns up to `limit` most recent persisted utterances in chronological
    /// (oldest-to-newest) order so replay and eval export preserve conversation
    /// flow. Stored text was already sanitized via `GuardedText` at insert time.
    pub fn recent_utterances(&self, limit: usize) -> Result<Vec<StoredUtterance>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT utterance_id, started_at_ms, ended_at_ms, guarded_text, engine_id, addressing_class
             FROM utterances
             ORDER BY started_at_ms DESC, rowid DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(StoredUtterance {
                utterance_id: r.get(0)?,
                started_at_ms: r.get(1)?,
                ended_at_ms: r.get(2)?,
                guarded_text: r.get(3)?,
                engine_id: r.get(4)?,
                addressing_class: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out.reverse();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test-only guarded summary constructor, sanctioned by `SPEC-11`
    /// (`__new_from_speech_guard` is legal inside `#[cfg(test)]` unit tests).
    fn guarded(s: &str) -> GuardedText {
        GuardedText::__new_from_speech_guard(s.to_string(), Vec::new())
    }

    #[test]
    fn episode_roundtrip_is_newest_first_with_entities() {
        let store = MimirStore::open_in_memory().unwrap();
        store
            .record_episode(
                1_000,
                5_000,
                &guarded("Q3 Panther Lake review"),
                &["Panther Lake".to_string(), "Q3 Budget".to_string()],
            )
            .unwrap();
        store
            .record_episode(6_000, 9_000, &guarded("OpenShift cluster sizing"), &[])
            .unwrap();
        store
            .record_episode(
                10_000,
                12_000,
                &guarded("Wrap-up and handoff"),
                &["Berlin".to_string()],
            )
            .unwrap();

        let recent = store.recent_episodes(2).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].ended_at_ms, 12_000);
        assert_eq!(recent[0].summary, "Wrap-up and handoff");
        assert_eq!(recent[0].entities, vec!["Berlin".to_string()]);
        assert_eq!(recent[1].ended_at_ms, 9_000);
        assert_eq!(recent[1].entities, Vec::<String>::new());

        let all = store.recent_episodes(10).unwrap();
        assert_eq!(all.len(), 3);
        assert!(all.windows(2).all(|w| w[0].ended_at_ms >= w[1].ended_at_ms));
        assert_eq!(
            all[2].entities,
            vec!["Panther Lake".to_string(), "Q3 Budget".to_string()]
        );
        assert!(all[0].id > all[2].id);
    }

    #[test]
    fn episodes_table_survives_reopen_and_respects_zero_limit() {
        let path = std::env::temp_dir().join(format!(
            "mimir-episode-test-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        {
            let store = MimirStore::open(&path).unwrap();
            store
                .record_episode(100, 200, &guarded("Persistent episode"), &["Entity".to_string()])
                .unwrap();
        }
        let reopened = MimirStore::open(&path).unwrap();
        let episodes = reopened.recent_episodes(5).unwrap();
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].summary, "Persistent episode");
        assert_eq!(episodes[0].entities, vec!["Entity".to_string()]);
        assert!(reopened.recent_episodes(0).unwrap().is_empty());
        drop(reopened);
        let _ = std::fs::remove_file(&path);
    }
}
