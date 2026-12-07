//! `LocalAgreement-2` streaming partial stabilizer (`REQ-STT-05`, `AC-055`).
//!
//! Raw streaming hypotheses flicker: a recognizer revises its trailing tokens
//! from window to window, and naive UI rendering erases tokens the user
//! already read. `LocalAgreement-2` confirms exactly the prefix that **two
//! consecutive emission windows agree on** and defers everything after it to
//! a softer `volatile_tail`, so a token is only ever "shown settled" once it
//! survived one revision round.
//!
//! Privacy contract (`SPEC-11`, `REQ-GRD-01`): the coordinator pipes the
//! **full concatenated hypothesis** through `SpeechGuard` *before* this
//! module runs, and the split halves are re-wrapped through the guard's
//! outbound chokepoint ([`SpeechGuard::sanitize_outbound`], a no-op on
//! already-redacted text — `mimir-guard` explicitly exempts `[REDACTED:…]`
//! placeholders from its scrubbers). A spoken secret can therefore never
//! straddle the `confirmed_prefix` / `volatile_tail` boundary unredacted:
//! by the time the boundary exists, the secret is already a placeholder.
//!
//! The [`crate::SttCoordinator`] emits, per partial:
//!
//! - `text` — the full guarded hypothesis (unchanged v1.0 semantics),
//! - `confirmed_prefix` — the longest token prefix agreed with the previous
//!   emission (empty on the first emission of an utterance),
//! - `volatile_tail` — the remaining tokens,
//! - `revision` — a monotonic per-utterance emission counter for
//!   deterministic UI diffing (`0` meant "unstabilized" in v1.0).

use mimir_core::{GuardedText, UtteranceId};
use mimir_guard::SpeechGuard;
use std::collections::HashMap;
use std::sync::RwLock;

/// Longest common prefix length, in whitespace tokens, of two hypotheses.
fn lcp_tokens(a: &[String], b: &[String]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

struct UtteranceTrack {
    /// Tokenized guarded hypothesis of the previous emission.
    prev_tokens: Vec<String>,
    /// Emissions so far (also the monotonic `revision`).
    revision: u64,
}

/// Per-utterance `LocalAgreement-2` state for one coordinator.
pub struct LocalAgreement2 {
    tracks: RwLock<HashMap<String, UtteranceTrack>>,
}

impl LocalAgreement2 {
    pub fn new() -> Self {
        Self {
            tracks: RwLock::new(HashMap::new()),
        }
    }

    /// Stabilize one streaming emission.
    ///
    /// `sanitized_full` MUST be the `SpeechGuard` verdict for the **entire**
    /// hypothesis (guard-before-split, `SPEC-11`). Returns
    /// `(confirmed_prefix, volatile_tail, revision)` as guarded text.
    pub fn stabilize(
        &self,
        guard: &SpeechGuard,
        utterance_id: &UtteranceId,
        sanitized_full: &GuardedText,
    ) -> (GuardedText, GuardedText, u64) {
        let tokens: Vec<String> = sanitized_full
            .as_str()
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let key = utterance_id.as_str().to_string();

        let (agreed, revision) = {
            let mut tracks = self.tracks.write().expect("la2 lock poisoned");
            let track = tracks.entry(key).or_insert(UtteranceTrack {
                prev_tokens: Vec::new(),
                revision: 0,
            });
            // LocalAgreement-2: the first emission has nothing to agree with,
            // so the whole hypothesis stays volatile.
            let agreed = if track.revision == 0 {
                0
            } else {
                lcp_tokens(&track.prev_tokens, &tokens)
            };
            track.prev_tokens = tokens.clone();
            track.revision += 1;
            (agreed, track.revision)
        };

        let prefix_str = tokens[..agreed].join(" ");
        let tail_str = tokens[agreed..].join(" ");
        // Re-wrap the already-guarded halves through the chokepoint. This is
        // idempotent on redacted text (placeholders are exempt from every
        // scrubber stage) and keeps `GuardedText` construction inside
        // `mimir-guard` (`AC-034`).
        (
            guard.sanitize_outbound(&prefix_str),
            guard.sanitize_outbound(&tail_str),
            revision,
        )
    }

    /// Drop per-utterance state once the utterance finalizes (or is
    /// discarded), keeping the map bounded.
    pub fn reset(&self, utterance_id: &UtteranceId) {
        self.tracks
            .write()
            .expect("la2 lock poisoned")
            .remove(utterance_id.as_str());
    }
}

impl Default for LocalAgreement2 {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mimir_core::RedactionKind;

    fn guarded(raw: &str, now_ms: i64) -> GuardedText {
        SpeechGuard::default().sanitize_partial(raw, now_ms).text
    }

    #[test]
    fn first_emission_is_fully_volatile_then_prefix_grows() {
        let la2 = LocalAgreement2::new();
        let guard = SpeechGuard::default();
        let uid = UtteranceId::new();

        let (p, t, r) = la2.stabilize(&guard, &uid, &guarded("and so my", 1_000));
        assert_eq!(p.as_str(), "");
        assert_eq!(t.as_str(), "and so my");
        assert_eq!(r, 1);

        let (p, t, r) = la2.stabilize(&guard, &uid, &guarded("and so my fellow", 1_032));
        assert_eq!(p.as_str(), "and so my");
        assert_eq!(t.as_str(), "fellow");
        assert_eq!(r, 2);
    }

    #[test]
    fn tail_flicker_never_rewrites_the_confirmed_prefix() {
        let la2 = LocalAgreement2::new();
        let guard = SpeechGuard::default();
        let uid = UtteranceId::new();

        la2.stabilize(&guard, &uid, &guarded("ask not", 1_000));
        la2.stabilize(&guard, &uid, &guarded("ask not watch", 1_032));
        // "watch" -> "what" flicker: the agreed prefix stops before it.
        let (p, t, _) = la2.stabilize(&guard, &uid, &guarded("ask not what", 1_064));
        assert_eq!(p.as_str(), "ask not");
        assert_eq!(t.as_str(), "what");
    }

    #[test]
    fn secret_straddling_the_boundary_stays_redacted_in_both_halves() {
        let la2 = LocalAgreement2::new();
        let guard = SpeechGuard::default();
        let uid = UtteranceId::new();

        // Emission 1: the PIN cue fires and the digit run is already masked.
        let g1 = guarded("mimir my pin is seven three one five", 1_000);
        assert!(g1.as_str().contains("[REDACTED:PIN]"));
        let (p1, t1, _) = la2.stabilize(&guard, &uid, &g1);
        for half in [p1.as_str(), t1.as_str(), g1.as_str()] {
            assert!(!half.contains("seven"));
            assert!(!half.contains("three"));
            assert!(!half.contains("one five"));
        }

        // Emission 2 extends the hypothesis across where the boundary now
        // falls: the secret must still be a placeholder in every field.
        let g2 = guarded("mimir my pin is seven three one five and then some", 1_032);
        let (p2, t2, _) = la2.stabilize(&guard, &uid, &g2);
        assert!(p2.as_str().contains("[REDACTED:PIN]") || t2.as_str().contains("[REDACTED:PIN]"));
        for half in [p2.as_str(), t2.as_str(), g2.as_str()] {
            assert!(!half.contains("seven"));
            assert!(!half.contains("one five"));
        }
    }

    #[test]
    fn sanitize_outbound_is_idempotent_on_every_placeholder_kind() {
        let guard = SpeechGuard::default();
        for kind in [
            RedactionKind::Password,
            RedactionKind::PinOrOtp,
            RedactionKind::PaymentCard,
            RedactionKind::Ssn,
            RedactionKind::SpelledSecret,
            RedactionKind::IsolatedDigits,
            RedactionKind::ApiKeyOrToken,
            RedactionKind::CooldownWindow,
            RedactionKind::CustomRule,
        ] {
            let placeholder = kind.placeholder();
            let rewrapped = guard.sanitize_outbound(placeholder);
            assert_eq!(rewrapped.as_str(), placeholder);
            assert!(!rewrapped.has_redactions(), "{kind:?} re-scrubbed");
        }
    }

    #[test]
    fn reset_returns_the_utterance_to_first_emission_semantics() {
        let la2 = LocalAgreement2::new();
        let guard = SpeechGuard::default();
        let uid = UtteranceId::new();
        la2.stabilize(&guard, &uid, &guarded("hello world", 1_000));
        la2.reset(&uid);
        let (p, t, r) = la2.stabilize(&guard, &uid, &guarded("hello world", 2_000));
        assert_eq!(p.as_str(), "");
        assert_eq!(t.as_str(), "hello world");
        assert_eq!(r, 1);
    }
}
