//! Metric math: normalized word-level WER (Levenshtein), streaming erasure,
//! and classification F1 — all deterministic pure functions with unit tests.

/// Normalize a transcript for comparison: lowercase, strip punctuation, and
/// collapse whitespace.
pub fn normalize_words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_ascii_alphanumeric())
                .to_ascii_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

/// Word-level Levenshtein edit distance between two token lists.
pub fn word_levenshtein(a: &[String], b: &[String]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, wa) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, wb) in b.iter().enumerate() {
            let cost = usize::from(wa != wb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Normalized word error rate: `levenshtein(ref, hyp) / |ref|`.
pub fn wer(reference: &str, hypothesis: &str) -> f64 {
    let r = normalize_words(reference);
    let h = normalize_words(hypothesis);
    if r.is_empty() {
        return if h.is_empty() { 0.0 } else { 1.0 };
    }
    word_levenshtein(&r, &h) as f64 / r.len() as f64
}

/// Longest-common-prefix token count.
fn lcp_tokens(a: &[String], b: &[String]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

/// `streaming_normalized_erasure` (`SPEC-12` §3): rewritten prefix token ratio
/// across consecutive `TranscriptEvent::Partial` updates of one utterance.
///
/// For each consecutive partial pair `(p_i, p_{i+1})` the "stable" text of
/// `p_i` is its `confirmed_prefix` when non-empty (a `LocalAgreement-2`
/// stabilized engine) and otherwise its full hypothesis `text` (an
/// unstabilized v1.0 engine). Tokens of `stable_i` absent from the common
/// prefix with `p_{i+1}` were rewritten (erased); the ratio is
/// `sum(erased) / sum(|stable|)`. Rewriting a stabilized prefix is punished
/// exactly like tail flicker, so the metric automatically rewards the W2
/// `LocalAgreement-2` track.
///
/// Consecutive partials with identical hypothesis text are collapsed first:
/// the v1.0 coordinator emits a preview on every voiced 32 ms frame, and
/// repeated identical updates carry no rewrite information — counting them
/// would make the ratio depend on emission cadence instead of flicker.
pub fn streaming_erasure(partials: &[(String, String)]) -> f64 {
    let (erased, total) = erasure_totals(partials);
    if total == 0 {
        0.0
    } else {
        erased as f64 / total as f64
    }
}

/// Pooled erasure numerator/denominator: `(erased_tokens, stable_tokens)`
/// over the deduplicated consecutive partial sequence.
pub fn erasure_totals(partials: &[(String, String)]) -> (usize, usize) {
    // Collapse consecutive updates whose hypothesis text is unchanged.
    let mut dedup: Vec<(Vec<String>, Vec<String>)> = Vec::new();
    for (prefix, text) in partials {
        let words = normalize_words(text);
        if dedup.last().map(|(_, t)| t == &words).unwrap_or(false) {
            continue;
        }
        let stable = if prefix.trim().is_empty() {
            words.clone()
        } else {
            normalize_words(prefix)
        };
        dedup.push((stable, words));
    }
    let mut erased = 0usize;
    let mut total = 0usize;
    for pair in dedup.windows(2) {
        let (stable, _) = &pair[0];
        let (_, next) = &pair[1];
        if stable.is_empty() {
            continue;
        }
        let kept = lcp_tokens(stable, next);
        erased += stable.len() - kept;
        total += stable.len();
    }
    (erased, total)
}

/// F1 for a binary classifier given (predicted_positive, actual_positive).
pub fn f1(tp: usize, fp: usize, fn_neg: usize) -> f64 {
    if tp + fp == 0 || tp + fn_neg == 0 {
        return 0.0;
    }
    let precision = tp as f64 / (tp + fp) as f64;
    let recall = tp as f64 / (tp + fn_neg) as f64;
    if precision + recall == 0.0 {
        0.0
    } else {
        2.0 * precision * recall / (precision + recall)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        normalize_words(s)
    }

    #[test]
    fn wer_counts_substitutions_and_deletions() {
        assert_eq!(wer("hello world", "hello world"), 0.0);
        assert_eq!(wer("hello world", "hello brave world"), 1.0 / 2.0);
        assert_eq!(wer("hello world", "hello"), 1.0 / 2.0);
        assert_eq!(wer("hello world", "halo world"), 1.0 / 2.0);
        // Punctuation and case are normalized away.
        assert_eq!(
            wer("And so, my fellow Americans!", "and so my fellow americans"),
            0.0
        );
    }

    #[test]
    fn word_levenshtein_matches_known_values() {
        assert_eq!(word_levenshtein(&words("a b c"), &words("a b c")), 0);
        assert_eq!(word_levenshtein(&words("a b c"), &words("a c")), 1);
        assert_eq!(word_levenshtein(&words(""), &words("a b")), 2);
    }

    #[test]
    fn erasure_zero_for_monotone_prefix_growth() {
        let partials: Vec<(String, String)> = ["and so", "and so my", "and so my fellow"]
            .iter()
            .map(|p| (String::new(), p.to_string()))
            .collect();
        assert_eq!(streaming_erasure(&partials), 0.0);
    }

    #[test]
    fn erasure_counts_tail_rewrites_on_unstabilized_partials() {
        // "follow" -> "fellow" rewrites the last token of a 4-token stable
        // hypothesis: 1 of 4 stable tokens erased.
        let partials: Vec<(String, String)> =
            [("", "and so my follow"), ("", "and so my fellow americans")]
                .iter()
                .map(|(p, t)| (p.to_string(), t.to_string()))
                .collect();
        assert!((streaming_erasure(&partials) - 1.0 / 4.0).abs() < 1e-9);
    }

    #[test]
    fn erasure_uses_confirmed_prefix_when_present() {
        // A LocalAgreement-2 engine rewrote one token of its 3-token
        // confirmed prefix ("what" -> "watch"): punished token-for-token.
        let partials: Vec<(String, String)> = [
            ("ask not what", "ask not what your"),
            ("ask not watch", "ask not watch this"),
        ]
        .iter()
        .map(|(p, t)| (p.to_string(), t.to_string()))
        .collect();
        assert!((streaming_erasure(&partials) - 1.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn erasure_ignores_repeated_identical_updates() {
        // The v1.0 coordinator re-emits the same preview every voiced frame;
        // repeats must not dilute the rewritten-prefix ratio.
        let partials: Vec<(String, String)> = [
            "and so by",
            "and so by",
            "and so by",
            "and so my",
            "and so my",
        ]
        .iter()
        .map(|p| (String::new(), p.to_string()))
        .collect();
        // Distinct sequence: "and so by" -> "and so my": 1 of 3 tokens erased.
        assert!((streaming_erasure(&partials) - 1.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn f1_balances_precision_and_recall() {
        assert!((f1(4, 0, 0) - 1.0).abs() < 1e-9);
        assert!((f1(4, 4, 0) - 2.0 * 0.5 / 1.5).abs() < 1e-9);
        assert_eq!(f1(0, 4, 4), 0.0);
    }
}
