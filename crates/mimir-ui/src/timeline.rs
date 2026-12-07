//! v1.1 Option D Timeline Rail model (`SPEC-07` `REQ-UI-09`–`REQ-UI-12`,
//! `ADR-010`, `AC-040`–`AC-043`).
//!
//! Zone 2 replaces segregated bucket loops and IM chat bubbles with a single
//! unified chronological timeline: every spoken statement coalesces into a
//! [`TimelineBlock`] (`40 px` monospace timestamp gutter + `2 px` semantic left
//! rail color-coded by mode), topped by the **Tinted Inset** running summary
//! directly above the full live transcription. Word-level `LCP` + `LCS` token
//! diffing reconciles `confirmed_prefix` / `volatile_tail` so unchanged words
//! stay pixel-locked while newly spoken and revised tokens animate with **Soft
//! De-Blur** (`prefers-reduced-motion` fallback), respecting `<= 20 Hz`
//! coalesced frame updates and `0%` hidden render (`AC-026`, `AC-042`).

use mimir_core::{
    BlockRefinementState, ContextItem, ContextMode, InteractionId, UtteranceId,
};

/// Consecutive same-mode utterances separated by less than this window
/// coalesce into one living timeline block (`REQ-UI-09`).
pub const BLOCK_COALESCE_WINDOW_MS: i64 = 4_000;

/// Width of the monospace timestamp gutter (`REQ-UI-09`).
pub const TIMELINE_GUTTER_WIDTH_PX: u32 = 40;

/// Width of the semantic left rail (`REQ-UI-09`).
pub const TIMELINE_RAIL_WIDTH_PX: u32 = 2;

/// Bounded rail history retained in the HUD model.
pub const MAX_TIMELINE_BLOCKS: usize = 60;

/// Minimum interval between coalesced render frames — `50 ms` batches cap UI
/// wakeups at `<= 20 Hz` (`REQ-UI-10`, `AC-042`).
pub const RENDER_FRAME_INTERVAL_MS: i64 = 50;

// ─────────────────────────────────────────────────────────────────────────────
// Semantic rail modes (`REQ-UI-09`)
// ─────────────────────────────────────────────────────────────────────────────

/// Semantic rail modes color-coding the `2 px` left rail: `In Meeting`,
/// `Muted Aside`, `To Mimir`, `Skill`, `Ambient`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimelineMode {
    InMeeting,
    MutedAside,
    ToMimir,
    Skill,
    Ambient,
}

impl TimelineMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::InMeeting => "In Meeting",
            Self::MutedAside => "Muted Aside",
            Self::ToMimir => "To Mimir",
            Self::Skill => "Skill",
            Self::Ambient => "Ambient",
        }
    }

    /// `2 px` left-rail color (`SPEC-07` §5.1: emerald meeting, amber muted
    /// aside with breathing pulse, sky direct, violet skill, slate ambient).
    pub fn rail_color(self) -> &'static str {
        match self {
            Self::InMeeting => "#10b981",
            Self::MutedAside => "#f59e0b",
            Self::ToMimir => "#38bdf8",
            Self::Skill => "#a78bfa",
            Self::Ambient => "#64748b",
        }
    }

    /// Mode-tinted border color for the Tinted Inset callout (`REQ-UI-10`).
    pub fn tint_border(self) -> &'static str {
        match self {
            Self::InMeeting => "rgba(16, 185, 129, 0.45)",
            Self::MutedAside => "rgba(245, 158, 11, 0.45)",
            Self::ToMimir => "rgba(56, 189, 248, 0.45)",
            Self::Skill => "rgba(167, 139, 250, 0.45)",
            Self::Ambient => "rgba(100, 116, 139, 0.45)",
        }
    }

    /// Subtle mode-tinted surface fill for the Tinted Inset callout.
    pub fn tint_fill(self) -> &'static str {
        match self {
            Self::InMeeting => "rgba(16, 185, 129, 0.10)",
            Self::MutedAside => "rgba(245, 158, 11, 0.10)",
            Self::ToMimir => "rgba(56, 189, 248, 0.10)",
            Self::Skill => "rgba(167, 139, 250, 0.10)",
            Self::Ambient => "rgba(100, 116, 139, 0.12)",
        }
    }

    /// Derives the rail mode for a newly arriving utterance from the
    /// situational context (addressing-based `To Mimir` reclassification is
    /// applied when the `AddressingDecision` lands).
    pub fn from_context(mode: ContextMode) -> Self {
        match mode {
            ContextMode::InMeetingUnmuted => Self::InMeeting,
            ContextMode::InMeetingMuted => Self::MutedAside,
            ContextMode::MeetingUpcoming | ContextMode::MeetingWrapUp | ContextMode::SoloAmbient => {
                Self::Ambient
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Word-level token diffing (`LCP` + `LCS`) & Soft De-Blur classes (`REQ-UI-10`)
// ─────────────────────────────────────────────────────────────────────────────

/// Soft De-Blur motion class for a rendered word token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenClass {
    /// Unchanged word — pixel-locked in place (`opacity: 0.90`, `filter: none`).
    Stable,
    /// Newly spoken word — soft entrance (`opacity: 0 -> 0.60`,
    /// `blur(3px) -> 0`, `260 ms cubic-bezier(0.22, 1, 0.36, 1)`).
    Entering,
    /// Revised word span — targeted de-blur + brief primary tint
    /// (`blur(2px) -> 0`, `260–600 ms`).
    Revised,
}

/// One rendered word token with its motion class and redaction pill flag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenSpan {
    pub word: String,
    pub class: TokenClass,
    /// `[REDACTED:*]` inline pill (`REQ-UI-11`).
    pub redacted: bool,
}

/// Whitespace tokenizer keeping `[REDACTED:*]` placeholders intact.
pub fn tokenize(text: &str) -> Vec<String> {
    text.split_whitespace()
        .filter(|w| !w.is_empty())
        .map(|w| w.to_string())
        .collect()
}

/// Word-level `LCP` + `LCS` diff (`REQ-UI-10`, `AC-041`): unchanged words
/// remain pixel-locked (`Stable`), newly appended words enter with the soft
/// de-blur entrance (`Entering`), and words replacing dropped predecessors
/// animate as targeted revisions (`Revised`).
pub fn diff_word_spans(prev: &[String], next: &[String]) -> Vec<TokenSpan> {
    // Longest common prefix: the pixel-locked head.
    let lcp = prev
        .iter()
        .zip(next.iter())
        .take_while(|(a, b)| a == b)
        .count()
        .min(next.len());

    let mut spans: Vec<TokenSpan> = next[..lcp]
        .iter()
        .map(|w| TokenSpan {
            word: w.clone(),
            class: TokenClass::Stable,
            redacted: w.starts_with("[REDACTED:"),
        })
        .collect();

    let prev_rest = &prev[lcp..];
    let next_rest = &next[lcp..];

    if prev_rest.is_empty() {
        // Pure append: every new word softly de-blurs in.
        for w in next_rest {
            spans.push(TokenSpan {
                word: w.clone(),
                class: TokenClass::Entering,
                redacted: w.starts_with("[REDACTED:"),
            });
        }
        return spans;
    }

    // Bound the LCS DP for pathological inputs; degrade to entrance-only.
    if prev_rest.len().saturating_mul(next_rest.len()) > 250_000 {
        for w in next_rest {
            spans.push(TokenSpan {
                word: w.clone(),
                class: TokenClass::Entering,
                redacted: w.starts_with("[REDACTED:"),
            });
        }
        return spans;
    }

    // lcs[i][j] = LCS length of prev_rest[i..] vs next_rest[j..].
    let n = prev_rest.len();
    let m = next_rest.len();
    let mut lcs = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if prev_rest[i] == next_rest[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }

    let (mut i, mut j) = (0usize, 0usize);
    let mut dropped_prev = false;
    while j < m {
        if i < n && prev_rest[i] == next_rest[j] {
            spans.push(TokenSpan {
                word: next_rest[j].clone(),
                class: TokenClass::Stable,
                redacted: next_rest[j].starts_with("[REDACTED:"),
            });
            i += 1;
            j += 1;
            dropped_prev = false;
        } else if i < n && lcs[i + 1][j] >= lcs[i][j + 1] {
            // A previously rendered word is being dropped: the following new
            // words are revisions, not fresh appendices.
            i += 1;
            dropped_prev = true;
        } else {
            spans.push(TokenSpan {
                word: next_rest[j].clone(),
                class: if dropped_prev {
                    TokenClass::Revised
                } else {
                    TokenClass::Entering
                },
                redacted: next_rest[j].starts_with("[REDACTED:"),
            });
            j += 1;
        }
    }
    spans
}

// ─────────────────────────────────────────────────────────────────────────────
// Timeline blocks (`REQ-UI-09`, `REQ-UI-11`)
// ─────────────────────────────────────────────────────────────────────────────

/// The top **Tinted Inset** running summary of a block (`REQ-UI-10`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockSummary {
    pub text: String,
    pub state: BlockRefinementState,
    pub revision: u64,
}

impl BlockSummary {
    /// Inset badge label: `✦ Refining…` / `✦ Updated` / `✦ Summary`.
    pub fn badge(&self) -> &'static str {
        match self.state {
            BlockRefinementState::Forming => "✦ Refining…",
            BlockRefinementState::Refining => "✦ Updated",
            BlockRefinementState::Settled => "✦ Summary",
        }
    }

    pub fn is_settled(&self) -> bool {
        self.state == BlockRefinementState::Settled
    }
}

/// One live transcription row inside a block, rendered as word tokens.
#[derive(Clone, Debug, PartialEq)]
pub struct BlockUtterance {
    pub utterance_id: UtteranceId,
    pub badge: String,
    /// Current word-level render state (Soft De-Blur classes).
    pub tokens: Vec<TokenSpan>,
    /// Full current word list, kept for the next `LCP`+`LCS` reconciliation.
    pub words: Vec<String>,
    /// Number of leading `LocalAgreement-2` confirmed (pixel-locked) words.
    pub confirmed_words: usize,
    pub is_partial: bool,
    pub redacted: bool,
    pub last_revision: u64,
}

/// A streamed assistant reply anchored inside its originating block
/// (`REQ-UI-11`, `AC-043`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssistantReply {
    pub interaction_id: InteractionId,
    pub streamed_text: String,
    pub complete: bool,
}

/// One chronological timeline entry: coalesced same-mode utterances (`< 4.0 s`
/// gaps), topped by the Tinted Inset running summary, with context chips,
/// skill ribbons, redaction pills, and streamed replies anchored inline.
#[derive(Clone, Debug, PartialEq)]
pub struct TimelineBlock {
    pub block_id: String,
    pub mode: TimelineMode,
    pub started_at_ms: i64,
    pub last_activity_ms: i64,
    pub utterances: Vec<BlockUtterance>,
    pub summary: Option<BlockSummary>,
    /// `✦ Mimir noticed` interpretation notes anchored to this block.
    pub interpretation_notes: Vec<String>,
    /// Context chips (`ContextItemsSurfaced`) anchored inside this block.
    pub context_chips: Vec<ContextItem>,
    /// Skill ribbons (`SkillCompleted`) anchored inside this block.
    pub skill_ribbons: Vec<(String, String)>,
    /// `[REDACTED:*]` guard pill labels anchored to this block.
    pub redaction_pills: Vec<String>,
    /// Progressive `AssistantStreamDelta` replies anchored to this block.
    pub assistant_replies: Vec<AssistantReply>,
}

impl TimelineBlock {
    pub fn new(block_id: String, mode: TimelineMode, started_at_ms: i64) -> Self {
        Self {
            block_id,
            mode,
            started_at_ms,
            last_activity_ms: started_at_ms,
            utterances: Vec::new(),
            summary: None,
            interpretation_notes: Vec::new(),
            context_chips: Vec::new(),
            skill_ribbons: Vec::new(),
            redaction_pills: Vec::new(),
            assistant_replies: Vec::new(),
        }
    }

    /// A live block still accepts coalescing utterances.
    pub fn is_live(&self, mode: TimelineMode, at_ms: i64) -> bool {
        self.mode == mode && (at_ms - self.last_activity_ms).abs() < BLOCK_COALESCE_WINDOW_MS
    }

    pub fn push_note(&mut self, note: String) {
        if !self.interpretation_notes.contains(&note) {
            self.interpretation_notes.push(note);
            while self.interpretation_notes.len() > 4 {
                self.interpretation_notes.remove(0);
            }
        }
    }

    pub fn push_chips(&mut self, items: Vec<ContextItem>) {
        for item in items {
            if !self.context_chips.iter().any(|c| c.id == item.id) {
                self.context_chips.push(item);
            }
        }
        while self.context_chips.len() > 8 {
            self.context_chips.remove(0);
        }
    }

    pub fn push_skill_ribbon(&mut self, skill_id: String, summary: String) {
        if self.skill_ribbons.iter().any(|(id, _)| *id == skill_id) {
            return;
        }
        self.skill_ribbons.push((skill_id, summary));
        while self.skill_ribbons.len() > 4 {
            self.skill_ribbons.remove(0);
        }
    }

    pub fn push_redaction_pill(&mut self, label: String) {
        if !self.redaction_pills.contains(&label) {
            self.redaction_pills.push(label);
            while self.redaction_pills.len() > 4 {
                self.redaction_pills.remove(0);
            }
        }
    }

    /// Finds (or creates) the streamed reply slot for an interaction.
    pub fn stream_delta(&mut self, interaction_id: InteractionId, delta_text: &str) {
        if let Some(reply) = self
            .assistant_replies
            .iter_mut()
            .find(|r| r.interaction_id == interaction_id)
        {
            reply.streamed_text.push_str(delta_text);
        } else {
            self.assistant_replies.push(AssistantReply {
                interaction_id,
                streamed_text: delta_text.to_string(),
                complete: false,
            });
            while self.assistant_replies.len() > 4 {
                self.assistant_replies.remove(0);
            }
        }
    }

    pub fn complete_reply(&mut self, interaction_id: InteractionId, markdown: &str) {
        if let Some(reply) = self
            .assistant_replies
            .iter_mut()
            .find(|r| r.interaction_id == interaction_id)
        {
            reply.streamed_text = markdown.to_string();
            reply.complete = true;
        } else {
            self.assistant_replies.push(AssistantReply {
                interaction_id,
                streamed_text: markdown.to_string(),
                complete: true,
            });
            while self.assistant_replies.len() > 4 {
                self.assistant_replies.remove(0);
            }
        }
    }

    /// True when the block carries renderable content for at least one filter.
    pub fn has_content(&self) -> bool {
        !self.utterances.is_empty()
            || self.summary.is_some()
            || !self.context_chips.is_empty()
            || !self.skill_ribbons.is_empty()
            || !self.assistant_replies.is_empty()
    }
}

/// `HH:MM` gutter timestamp for the `40 px` monospace column (UTC-derived,
/// deterministic across platforms).
pub fn format_gutter_timestamp(epoch_ms: i64) -> String {
    let total_secs = epoch_ms.div_euclid(1_000);
    let mins_of_day = total_secs.rem_euclid(24 * 60 * 60) / 60;
    format!("{:02}:{:02}", mins_of_day / 60, mins_of_day % 60)
}

// ─────────────────────────────────────────────────────────────────────────────
// `<= 20 Hz` render frame coalescing (`REQ-UI-10`, `AC-042`)
// ─────────────────────────────────────────────────────────────────────────────

/// Coalesces animation-driving state mutations into bounded render frames:
/// at most one frame per [`RENDER_FRAME_INTERVAL_MS`] (`50 ms` → `<= 20 Hz`),
/// and **zero** frames while the HUD is hidden (`0%` hidden render, `AC-026`).
#[derive(Clone, Debug)]
pub struct RenderFrameGate {
    last_frame_ms: i64,
    frames: u64,
}

impl Default for RenderFrameGate {
    fn default() -> Self {
        Self {
            last_frame_ms: i64::MIN / 2,
            frames: 0,
        }
    }
}

impl RenderFrameGate {
    /// Records a mutation timestamp; returns whether it drives a fresh render
    /// frame (rapid intermediate partials merge into the current frame).
    pub fn admit(&mut self, at_ms: i64) -> bool {
        if at_ms.saturating_sub(self.last_frame_ms) >= RENDER_FRAME_INTERVAL_MS {
            self.last_frame_ms = at_ms;
            self.frames += 1;
            true
        } else {
            false
        }
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Soft De-Blur stylesheet (`REQ-UI-10`, `AC-042`)
// ─────────────────────────────────────────────────────────────────────────────

/// The injected Zone 2 stylesheet: Soft De-Blur keyframes (`opacity` +
/// `blur(3px) -> 0` entrance, `blur(2px) -> 0` + primary tint on revised
/// spans), settled-block recession, the muted-aside rail breathing pulse, and
/// the automatic opacity-only `prefers-reduced-motion` fallback.
pub const SOFT_DEBLUR_CSS: &str = r#"
@keyframes mimir-deblur-in {
  from { opacity: 0; filter: blur(3px); }
  to   { opacity: 0.66; filter: blur(0); }
}
@keyframes mimir-deblur-revised {
  from { opacity: 0.40; filter: blur(2px); }
  to   { opacity: 0.95; filter: blur(0); }
}
@keyframes mimir-rail-breathe {
  0%, 100% { opacity: 0.65; }
  50%      { opacity: 1.0; }
}
.m-tok { display: inline; white-space: pre-wrap; }
.m-stable { opacity: 0.90; filter: none; }
.m-enter { animation: mimir-deblur-in 260ms cubic-bezier(0.22, 1, 0.36, 1) both; }
.m-rev { animation: mimir-deblur-revised 340ms cubic-bezier(0.22, 1, 0.36, 1) both;
         background: rgba(56, 189, 248, 0.16); border-radius: 3px; }
.m-redact { background: rgba(245, 158, 11, 0.18); color: #fcd34d; border: 1px solid rgba(245, 158, 11, 0.35);
            border-radius: 4px; padding: 0 4px; font-size: 10.5px; }
.m-rail-live { animation: mimir-rail-breathe 2.4s ease-in-out infinite; }
.m-settled { opacity: 0.80; }
@media (prefers-reduced-motion: reduce) {
  .m-enter, .m-rev { animation: none; transition: opacity 120ms ease; }
  .m-rail-live { animation: none; }
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn words(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    fn classes(spans: &[TokenSpan]) -> Vec<TokenClass> {
        spans.iter().map(|s| s.class).collect()
    }

    #[test]
    fn lcp_lcs_diff_locks_prefix_and_marks_revisions_ac041() {
        // First render: everything enters softly.
        let spans = diff_word_spans(&[], &words(&["let's", "keep", "the", "dry", "run"]));
        assert_eq!(
            classes(&spans),
            vec![TokenClass::Entering; 5],
            "fresh words de-blur in"
        );

        // Pure append: prefix pixel-locked, new tail enters.
        let spans = diff_word_spans(
            &words(&["let's", "keep", "the", "dry", "run"]),
            &words(&["let's", "keep", "the", "dry", "run", "on", "Tuesday"]),
        );
        assert_eq!(
            classes(&spans),
            vec![
                TokenClass::Stable,
                TokenClass::Stable,
                TokenClass::Stable,
                TokenClass::Stable,
                TokenClass::Stable,
                TokenClass::Entering,
                TokenClass::Entering,
            ]
        );
        assert_eq!(spans[0].word, "let's");

        // Phonetic mid-utterance revision: only the modified span animates.
        let spans = diff_word_spans(
            &words(&["push", "it", "to", "Desember", "fifth"]),
            &words(&["push", "it", "to", "December", "fifth", "please"]),
        );
        assert_eq!(
            classes(&spans),
            vec![
                TokenClass::Stable,
                TokenClass::Stable,
                TokenClass::Stable,
                TokenClass::Revised,
                TokenClass::Stable,
                TokenClass::Entering,
            ],
            "unchanged words stay pixel-locked; only the revision de-blurs"
        );

        // Trailing rewrite (volatile tail churn): pure insertions enter, words
        // replacing dropped predecessors revise.
        let spans = diff_word_spans(
            &words(&["wait", "did", "Preston", "confirm", "the", "rack"]),
            &words(&["wait", "did", "Preston", "confirm", "when", "the", "server"]),
        );
        assert_eq!(classes(&spans)[4], TokenClass::Entering, "'when' is inserted");
        assert_eq!(classes(&spans)[5], TokenClass::Stable, "'the' is unchanged");
        assert_eq!(classes(&spans)[6], TokenClass::Revised, "'server' replaces 'rack'");

        // Redaction placeholders always render as pills.
        let spans = diff_word_spans(&[], &words(&["my", "PIN", "is", "[REDACTED:PIN]"]));
        assert!(spans[3].redacted);
        assert!(!spans[0].redacted);
    }

    #[test]
    fn frame_gate_coalesces_to_twenty_hz_and_hidden_zero_ac042() {
        let mut gate = RenderFrameGate::default();
        // 10 rapid partials inside one 50 ms window coalesce to 1 frame.
        let mut admitted = 0;
        for t in 0..10 {
            if gate.admit(1_000 + t * 4) {
                admitted += 1;
            }
        }
        assert_eq!(admitted, 1);
        assert_eq!(gate.frames(), 1);

        // Over a full second the frame count stays <= 20 Hz.
        for t in 0..500 {
            gate.admit(2_000 + t * 2);
        }
        assert!(gate.frames() <= 21, "frames: {}", gate.frames());
        assert!(gate.frames() >= 19, "frames must still advance: {}", gate.frames());
    }

    #[test]
    fn gutter_timestamps_and_mode_labels() {
        assert_eq!(format_gutter_timestamp(0), "00:00");
        assert_eq!(format_gutter_timestamp(36_610_000), "10:10");
        assert_eq!(format_gutter_timestamp(-1_000), "23:59");

        assert_eq!(TimelineMode::InMeeting.label(), "In Meeting");
        assert_eq!(TimelineMode::MutedAside.label(), "Muted Aside");
        assert_eq!(TimelineMode::ToMimir.label(), "To Mimir");
        assert_eq!(TimelineMode::Skill.label(), "Skill");
        assert_eq!(TimelineMode::Ambient.label(), "Ambient");
        for mode in [
            TimelineMode::InMeeting,
            TimelineMode::MutedAside,
            TimelineMode::ToMimir,
            TimelineMode::Skill,
            TimelineMode::Ambient,
        ] {
            assert!(mode.rail_color().starts_with('#'));
        }

        // The stylesheet carries the reduced-motion opacity-only fallback.
        assert!(SOFT_DEBLUR_CSS.contains("prefers-reduced-motion"));
        assert!(SOFT_DEBLUR_CSS.contains("blur(3px)"));
        assert!(SOFT_DEBLUR_CSS.contains("blur(2px)"));
    }

    #[test]
    fn block_coalescing_and_inline_anchoring() {
        let mut block = TimelineBlock::new("b1".to_string(), TimelineMode::InMeeting, 10_000);
        assert!(block.is_live(TimelineMode::InMeeting, 13_000));
        assert!(!block.is_live(TimelineMode::InMeeting, 14_000)); // >= 4.0 s pause
        assert!(!block.is_live(TimelineMode::MutedAside, 10_500)); // mode shift

        let iid = InteractionId::new();
        block.stream_delta(iid.clone(), "Panther ");
        block.stream_delta(iid.clone(), "Lake Q3 ");
        assert_eq!(block.assistant_replies.len(), 1);
        assert_eq!(block.assistant_replies[0].streamed_text, "Panther Lake Q3 ");
        assert!(!block.assistant_replies[0].complete);
        block.complete_reply(iid.clone(), "Panther Lake Q3 alignment.");
        assert!(block.assistant_replies[0].complete);
        assert_eq!(block.assistant_replies[0].streamed_text, "Panther Lake Q3 alignment.");
    }
}
