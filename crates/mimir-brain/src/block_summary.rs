//! v1.1 Progressive running statement summaries & timeline block anchoring
//! (`SPEC-04` `REQ-BRN-08`, `SPEC-07` `ADR-010`, `AC-044`).
//!
//! As statements form, self-correct, and settle, `mimir-brain` coalesces the
//! originating utterances into a logical **timeline block** (mirroring the HUD's
//! `< 4.0 s` same-mode coalescing rule, `REQ-UI-09`) and emits monotonic
//! [`BrainEvent::BlockRefined`](mimir_core::BrainEvent::BlockRefined) updates
//! (`Forming` -> `Refining` -> `Settled`) whose guarded running summary powers
//! the top **Tinted Inset** in Zone 2. Tier-1 fast LLM passes refresh the
//! summary opportunistically (piggybacked on the ambient batch call so batching
//! budgets from `AC-012`/`AC-013` are preserved); the deterministic
//! [`LocalHeuristicLlmProvider`](crate::LocalHeuristicLlmProvider) fallback
//! synthesizes an equivalent summary fully offline.

use mimir_core::{
    AddressingClass, BlockRefinementState, ContextMode, GuardedText, SituationalContext,
    UtteranceId,
};
use std::collections::VecDeque;

/// Consecutive same-mode utterances separated by less than this window coalesce
/// into one living timeline block instead of spawning fragmented cards
/// (`SPEC-07` `REQ-UI-09`). A pause `>= 4.0 s`, mode change, or topic shift
/// settles the entry and advances the rail downward.
pub const BLOCK_COALESCE_WINDOW_MS: i64 = 4_000;

/// Hard word cap enforced on every running-summary synthesis path so the
/// Tinted Inset stays a glanceable callout, never a paragraph.
pub const RUNNING_SUMMARY_WORD_CAP: usize = 24;

/// Bounded number of recent utterance texts retained per block for
/// deterministic running-summary digestion.
const MAX_BLOCK_TEXTS: usize = 8;

/// Bounded number of utterance anchors retained per block (the HUD only needs
/// to match recent anchors when attaching chips / ribbons chronologically).
const MAX_BLOCK_ANCHORS: usize = 64;

/// Deterministic mid-thought self-correction markers. When a marker fires the
/// block enters `Refining` and the deterministic digest emphasizes the
/// corrected tail instead of the stale prefix (`AC-044`).
const SELF_CORRECTION_MARKERS: &[&str] = &[
    "actually",
    "no wait",
    "wait no",
    "wait wait",
    "sorry",
    "i mean",
    "scratch that",
    "on second thought",
    "correction",
    "rather",
];

/// Lowercases and collapses all non-alphanumeric characters to single spaces so
/// marker matching is robust across punctuation ("afternoon—actually no,").
fn normalized_words(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push(' ');
    let mut last_space = true;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '\'' {
            out.push(ch.to_ascii_lowercase());
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    if !last_space {
        out.push(' ');
    }
    out
}

/// Returns the self-correction marker spoken in `text`, if any.
pub fn detect_self_correction(text: &str) -> Option<&'static str> {
    let padded = normalized_words(text);
    SELF_CORRECTION_MARKERS
        .iter()
        .copied()
        .find(|m| padded.contains(&format!(" {m} ")))
}

/// Extracts the corrected tail following a self-correction marker, trimming the
/// marker itself plus one optional filler negation ("no,", "wait,", ...).
fn correction_tail(text: &str, marker: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let Some(pos) = lower.find(marker) else {
        return text.trim().to_string();
    };
    let mut tail = text[pos + marker.len()..].trim();
    for filler in ["no", "wait", "sorry", "hmm", "well", "instead"] {
        let prefix = format!("{filler}, ").to_ascii_lowercase();
        if tail.to_ascii_lowercase().starts_with(&prefix) && tail.len() > prefix.len() {
            tail = &tail[prefix.len()..];
            break;
        }
    }
    tail.trim_start_matches([',', ':', ';', '.', '-', '—']).trim().to_string()
}

/// Deterministic offline running-summary digest (`AC-044` fallback path).
///
/// When the statement self-corrected mid-thought the digest leads with the
/// corrected tail ("Revised: push it to October fifth …") so the Tinted Inset
/// reflects the speaker's actual intent; otherwise it is a word-capped digest
/// of the coalesced statement.
pub fn deterministic_running_summary(texts: &[&str]) -> String {
    if let Some(idx) = texts.iter().rposition(|t| detect_self_correction(t).is_some()) {
        let marker = detect_self_correction(texts[idx]).expect("marker checked above");
        let tail = correction_tail(texts[idx], marker);
        if !tail.is_empty() {
            let capped = truncate_words(&tail, RUNNING_SUMMARY_WORD_CAP.saturating_sub(1).max(1));
            return format!("Revised: {capped}");
        }
    }
    let joined = texts.join(" ");
    truncate_words(&joined, RUNNING_SUMMARY_WORD_CAP)
}

pub fn truncate_words(s: &str, max_words: usize) -> String {
    let words: Vec<&str> = s.split_whitespace().collect();
    if words.len() <= max_words {
        words.join(" ")
    } else {
        format!("{}…", words[..max_words].join(" "))
    }
}

/// Stable timeline-block mode key derived from the addressing classification
/// and situational context — the brain-side mirror of the HUD's semantic rail
/// modes (`In Meeting`, `Muted Aside`, `To Mimir`, `Ambient`).
pub fn block_mode_key(addressing: &AddressingClass, ctx: &SituationalContext) -> String {
    if *addressing == AddressingClass::DirectToMimir {
        "to-mimir".to_string()
    } else {
        match ctx.mode {
            ContextMode::InMeetingUnmuted => "in-meeting",
            ContextMode::InMeetingMuted => "muted-aside",
            ContextMode::MeetingUpcoming | ContextMode::MeetingWrapUp | ContextMode::SoloAmbient => {
                "ambient"
            }
        }
        .to_string()
    }
}

/// The living statement currently being refined on the timeline rail.
#[derive(Clone, Debug)]
pub struct ActiveBlock {
    pub block_id: String,
    pub mode_key: String,
    /// Chronological anchors: the utterances coalesced into this block
    /// (bounded to the most recent [`MAX_BLOCK_ANCHORS`]).
    pub utterance_ids: Vec<UtteranceId>,
    /// Bounded recent guarded utterance texts for deterministic digests.
    pub recent_texts: VecDeque<String>,
    pub started_at_ms: i64,
    pub last_ended_ms: i64,
    /// Monotonic per-block revision counter for deterministic UI diffing.
    pub revision: u64,
    pub state: BlockRefinementState,
    pub self_corrected: bool,
    /// Current guarded running summary powering the Tinted Inset
    /// (`REQ-GRD-01`: always produced by `SpeechGuard::sanitize_outbound`).
    pub summary: GuardedText,
}

impl ActiveBlock {
    pub fn new(
        block_id: String,
        mode_key: String,
        utterance_id: UtteranceId,
        text: &str,
        now_ms: i64,
    ) -> Self {
        let mut recent_texts = VecDeque::new();
        recent_texts.push_back(text.to_string());
        Self {
            block_id,
            mode_key,
            utterance_ids: vec![utterance_id],
            recent_texts,
            started_at_ms: now_ms,
            last_ended_ms: now_ms,
            revision: 1,
            state: BlockRefinementState::Forming,
            self_corrected: false,
            summary: GuardedText::default(),
        }
    }

    /// Same-mode coalescing rule (`REQ-UI-09`): consecutive same-mode
    /// utterances separated by `< 4.0 s` join the living block.
    pub fn should_coalesce(&self, mode_key: &str, now_ms: i64) -> bool {
        self.should_coalesce_with_window(mode_key, now_ms, BLOCK_COALESCE_WINDOW_MS)
    }

    /// Same-mode coalescing rule with a runtime-adjustable merge window (`SPEC-04`, `SPEC-07`).
    pub fn should_coalesce_with_window(&self, mode_key: &str, now_ms: i64, window_ms: i64) -> bool {
        self.mode_key == mode_key && (now_ms - self.last_ended_ms).abs() < window_ms.max(500)
    }

    /// Coalesces another utterance into the living block. Reopening a settled
    /// block returns it to `Refining` so the Tinted Inset keeps tracking.
    pub fn push_utterance(&mut self, utterance_id: UtteranceId, text: &str, now_ms: i64) {
        self.utterance_ids.push(utterance_id);
        while self.utterance_ids.len() > MAX_BLOCK_ANCHORS {
            self.utterance_ids.remove(0);
        }
        self.recent_texts.push_back(text.to_string());
        while self.recent_texts.len() > MAX_BLOCK_TEXTS {
            self.recent_texts.pop_front();
        }
        self.last_ended_ms = now_ms;
        if detect_self_correction(text).is_some() {
            self.self_corrected = true;
        }
        self.state = BlockRefinementState::Refining;
        self.revision += 1;
    }

    /// Locks the statement: advances to `Settled` (idempotent) and returns
    /// whether the state actually transitioned.
    pub fn settle(&mut self) -> bool {
        if self.state == BlockRefinementState::Settled {
            return false;
        }
        self.state = BlockRefinementState::Settled;
        self.revision += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_mode(mode: ContextMode) -> SituationalContext {
        SituationalContext {
            mode,
            ..SituationalContext::default()
        }
    }

    #[test]
    fn detects_mid_thought_self_corrections_deterministically() {
        assert_eq!(
            detect_self_correction("Let's keep the dry run on Tuesday afternoon—actually no, push it to October fifth"),
            Some("actually")
        );
        assert_eq!(detect_self_correction("wait, no, that's the wrong port"), Some("wait no"));
        assert_eq!(
            detect_self_correction("Sorry, I mean the staging cluster"),
            Some("sorry")
        );
        assert_eq!(
            detect_self_correction("on second thought let's ship Friday"),
            Some("on second thought")
        );
        // Benign words containing marker substrings must not trip the gate.
        assert_eq!(detect_self_correction("factual review of the Q3 roadmap"), None);
        assert_eq!(detect_self_correction("the rack arrives tomorrow"), None);
        assert_eq!(
            detect_self_correction("let's wait for the server rack update"),
            None
        );
    }

    #[test]
    fn deterministic_summary_prefers_corrected_tail() {
        let summary = deterministic_running_summary(&[
            "Let's keep the dry run on Tuesday afternoon",
            "actually no, push it to October fifth so the rack arrives in time",
        ]);
        assert!(summary.starts_with("Revised: "), "got: {summary}");
        assert!(summary.contains("October fifth"), "got: {summary}");
        assert!(!summary.contains("Tuesday"), "got: {summary}");
        assert!(summary.split_whitespace().count() <= RUNNING_SUMMARY_WORD_CAP);

        let plain = deterministic_running_summary(&["Align the Panther Lake QBR with Q3 enablement"]);
        assert_eq!(plain, "Align the Panther Lake QBR with Q3 enablement");

        let long = deterministic_running_summary(&[&"word ".repeat(60)]);
        assert!(long.split_whitespace().count() <= RUNNING_SUMMARY_WORD_CAP);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn blocks_coalesce_same_mode_under_four_seconds_only() {
        let ctx = ctx_mode(ContextMode::InMeetingUnmuted);
        let mut block = ActiveBlock::new(
            "blk-000001".to_string(),
            block_mode_key(&AddressingClass::MeetingSpeech, &ctx),
            UtteranceId::new(),
            "First statement",
            1_000,
        );
        assert_eq!(block.state, BlockRefinementState::Forming);
        assert_eq!(block.revision, 1);

        // Same mode, 2.5 s gap -> coalesces and refines.
        assert!(block.should_coalesce(&block.mode_key.clone(), 3_500));
        block.push_utterance(UtteranceId::new(), "Second statement", 3_500);
        assert_eq!(block.state, BlockRefinementState::Refining);
        assert_eq!(block.revision, 2);
        assert_eq!(block.utterance_ids.len(), 2);

        // Same mode but >= 4.0 s pause -> the rail advances to a new block.
        assert!(!block.should_coalesce(&block.mode_key.clone(), 7_500));

        // Mode change always splits, even with a tiny gap.
        let to_mimir = block_mode_key(&AddressingClass::DirectToMimir, &ctx);
        assert_ne!(to_mimir, block.mode_key);
        assert!(!block.should_coalesce(&to_mimir, 3_600));

        // Muted aside vs in-meeting are distinct rail modes.
        let muted = ctx_mode(ContextMode::InMeetingMuted);
        assert_ne!(
            block_mode_key(&AddressingClass::MeetingSpeech, &muted),
            block.mode_key
        );

        // Settling is monotonic-idempotent.
        assert!(block.settle());
        assert_eq!(block.state, BlockRefinementState::Settled);
        assert_eq!(block.revision, 3);
        assert!(!block.settle());
        assert_eq!(block.revision, 3);

        // Reopening a settled block returns it to Refining.
        block.push_utterance(UtteranceId::new(), "One more thing", 4_000);
        assert_eq!(block.state, BlockRefinementState::Refining);
    }
}
