//! `mimir-guard`: Ultra-low-power, sub-100 µs deterministic spoken-secret, PIN,
//! payment card, SSN, and API-key redaction chokepoint (`SPEC-11`, `ADR-008`).
//!
//! This is the **only** crate in the workspace authorized to construct [`GuardedText`].

use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use mimir_core::config::GuardConfig;
use mimir_core::{GuardVerdict, GuardedText, RedactionKind};
use regex::{Regex, RegexSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::OnceLock;

struct CompiledAutomata {
    password_cues: AhoCorasick,
    pin_cues: AhoCorasick,
    card_ssn_cues: AhoCorasick,
    secret_regex_set: RegexSet,
    api_key_re: Regex,
    ssn_re: Regex,
    digit_candidate_re: Regex,
}

static AUTOMATA: OnceLock<CompiledAutomata> = OnceLock::new();

const PASSWORD_CUES: &[&str] = &[
    "password is",
    "my password",
    "the password",
    "wifi password",
    "wi-fi password",
    "passcode is",
    "my passcode",
    "passphrase is",
    "my passphrase",
    "master password",
    "secret key is",
    "api key is",
    "access token is",
    "seed phrase",
    "recovery phrase",
];

const PIN_CUES: &[&str] = &[
    "my pin",
    "pin is",
    "pin number",
    "security code",
    "verification code",
    "one time code",
    "one-time code",
    "two factor code",
    "two-factor code",
    "auth code",
    "mfa code",
    "otp is",
    "cvv is",
    "cvv number",
];

const CARD_SSN_CUES: &[&str] = &[
    "social security",
    "ssn is",
    "card number is",
    "credit card is",
    "debit card is",
];

fn automata() -> &'static CompiledAutomata {
    AUTOMATA.get_or_init(|| {
        let build_ac = |patterns: &[&str]| {
            AhoCorasickBuilder::new()
                .ascii_case_insensitive(true)
                .match_kind(MatchKind::LeftmostFirst)
                .build(patterns)
                .expect("valid Aho-Corasick patterns")
        };

        let api_patterns = [
            r"sk-[A-Za-z0-9_-]{16,}",
            r"AIza[0-9A-Za-z_-]{35}",
            r"gh[pousr]_[A-Za-z0-9]{20,}",
            r"github_pat_[A-Za-z0-9_]{22,}",
            r"glpat-[A-Za-z0-9_-]{20,}",
            r"xox[baprs]-[A-Za-z0-9-]{16,}",
            r"AKIA[0-9A-Z]{16}",
            r"eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
            r"(?i)bearer\s+[A-Za-z0-9._~+/=-]{20,}",
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
        ];

        let combined_api = api_patterns.join("|");

        CompiledAutomata {
            password_cues: build_ac(PASSWORD_CUES),
            pin_cues: build_ac(PIN_CUES),
            card_ssn_cues: build_ac(CARD_SSN_CUES),
            secret_regex_set: RegexSet::new(api_patterns).expect("valid linear RegexSet"),
            api_key_re: Regex::new(&combined_api).expect("valid combined API key regex"),
            ssn_re: Regex::new(r"\b\d{3}-\d{2}-\d{4}\b").expect("valid SSN regex"),
            digit_candidate_re: Regex::new(r"\b(?:\d[ -]?){13,19}\b")
                .expect("valid card candidate regex"),
        }
    })
}

/// Stateful (lock-free atomic cooldown) post-STT & outbound redaction engine.
pub struct SpeechGuard {
    scrub_audio_on_secret: bool,
    cooldown_duration_ms: u32,
    custom_cues: Option<AhoCorasick>,
    cooldown_until_ms: AtomicI64,
}

impl Default for SpeechGuard {
    fn default() -> Self {
        Self::new(GuardConfig::default())
    }
}

impl SpeechGuard {
    pub fn new(cfg: GuardConfig) -> Self {
        let custom_cues = if cfg.custom_secret_cues.is_empty() {
            None
        } else {
            Some(
                AhoCorasickBuilder::new()
                    .ascii_case_insensitive(true)
                    .match_kind(MatchKind::LeftmostFirst)
                    .build(&cfg.custom_secret_cues)
                    .expect("valid custom cues"),
            )
        };
        // Eagerly warm static automata once so even the very first utterance runs in < 50 µs.
        let _ = automata();
        Self {
            scrub_audio_on_secret: cfg.scrub_audio_on_secret,
            cooldown_duration_ms: cfg.sensitive_cooldown_ms,
            custom_cues,
            cooldown_until_ms: AtomicI64::new(0),
        }
    }

    pub fn clear_cooldown(&self) {
        self.cooldown_until_ms.store(0, Ordering::Relaxed);
    }

    pub fn is_in_cooldown(&self, now_ms: i64) -> bool {
        now_ms < self.cooldown_until_ms.load(Ordering::Relaxed)
    }

    /// Convenience helper for trusted static/system labels or outbound plain strings.
    pub fn sanitize_outbound(&self, raw: &str) -> GuardedText {
        self.inspect_internal(raw, 0, false).text
    }

    /// Screen streaming partial STT text (`SPEC-02`, `SPEC-11`).
    pub fn sanitize_partial(&self, raw: &str, now_ms: i64) -> GuardVerdict {
        self.inspect_internal(raw, now_ms, true)
    }

    /// Screen finalized STT utterance text (`SPEC-02`, `SPEC-11`).
    pub fn sanitize_final(&self, raw: &str, now_ms: i64) -> GuardVerdict {
        self.inspect_internal(raw, now_ms, true)
    }

    fn inspect_internal(&self, raw: &str, now_ms: i64, apply_cooldown: bool) -> GuardVerdict {
        if raw.is_empty() {
            return GuardVerdict {
                text: GuardedText::__new_from_speech_guard(String::new(), Vec::new()),
                quarantine_utterance: false,
                scrub_disk_audio: false,
                arm_cooldown_ms: None,
            };
        }

        // Fast check 0: Active sensitive cooldown window from a just-spoken password/PIN cue.
        if apply_cooldown && now_ms > 0 && self.is_in_cooldown(now_ms) {
            let redactions = vec![RedactionKind::CooldownWindow];
            return GuardVerdict {
                text: GuardedText::__new_from_speech_guard(
                    RedactionKind::CooldownWindow.placeholder().to_string(),
                    redactions,
                ),
                quarantine_utterance: true,
                scrub_disk_audio: self.scrub_audio_on_secret,
                arm_cooldown_ms: None,
            };
        }

        let auto = automata();
        let mut working = raw.to_string();
        let mut redactions: Vec<RedactionKind> = Vec::new();
        let mut arm_cooldown = false;

        // Stage 1: Cue-triggered clauses (passwords, PINs, card/SSN cues, custom cues).
        if let Some(m) = auto.password_cues.find(&working) {
            working = redact_after_cue(&working, m.end(), RedactionKind::Password);
            push_unique(&mut redactions, RedactionKind::Password);
            arm_cooldown = true;
        }
        if let Some(m) = auto.pin_cues.find(&working) {
            working = redact_after_cue(&working, m.end(), RedactionKind::PinOrOtp);
            push_unique(&mut redactions, RedactionKind::PinOrOtp);
            arm_cooldown = true;
        }
        if let Some(m) = auto.card_ssn_cues.find(&working) {
            let kind = if working[m.start()..m.end()]
                .to_ascii_lowercase()
                .contains("social")
                || working[m.start()..m.end()]
                    .to_ascii_lowercase()
                    .contains("ssn")
            {
                RedactionKind::Ssn
            } else {
                RedactionKind::PaymentCard
            };
            working = redact_after_cue(&working, m.end(), kind);
            push_unique(&mut redactions, kind);
            arm_cooldown = true;
        }
        if let Some(custom) = &self.custom_cues {
            if let Some(m) = custom.find(&working) {
                working = redact_after_cue(&working, m.end(), RedactionKind::CustomRule);
                push_unique(&mut redactions, RedactionKind::CustomRule);
                arm_cooldown = true;
            }
        }

        // Stage 2: Spoken single-digit runs (>= 6 spoken digits in a row) & spoken Luhn/SSN runs,
        // plus spelled-out / NATO phonetic character dictation.
        if let Some((scrubbed, kind)) = scrub_spoken_digits_and_spelling(&working) {
            working = scrubbed;
            push_unique(&mut redactions, kind);
            arm_cooldown = true;
        }

        // Stage 3: Written/transcribed SSN (`123-45-6789`) & Luhn payment card candidates.
        if auto.ssn_re.is_match(&working) {
            working = auto
                .ssn_re
                .replace_all(&working, RedactionKind::Ssn.placeholder())
                .into_owned();
            push_unique(&mut redactions, RedactionKind::Ssn);
            arm_cooldown = true;
        }

        if auto.digit_candidate_re.is_match(&working) {
            let mut card_found = false;
            working = auto
                .digit_candidate_re
                .replace_all(&working, |caps: &regex::Captures<'_>| {
                    let s = &caps[0];
                    if passes_luhn(s) {
                        card_found = true;
                        RedactionKind::PaymentCard.placeholder().to_string()
                    } else {
                        s.to_string()
                    }
                })
                .into_owned();
            if card_found {
                push_unique(&mut redactions, RedactionKind::PaymentCard);
                arm_cooldown = true;
            }
        }

        // Stage 4: Known API key/JWT/private-key formats + high-entropy token check.
        if auto.secret_regex_set.is_match(&working) {
            working = auto
                .api_key_re
                .replace_all(&working, RedactionKind::ApiKeyOrToken.placeholder())
                .into_owned();
            push_unique(&mut redactions, RedactionKind::ApiKeyOrToken);
        }
        if let Some(scrubbed) = scrub_high_entropy_tokens(&working) {
            working = scrubbed;
            push_unique(&mut redactions, RedactionKind::ApiKeyOrToken);
        }

        let armed_ms = if apply_cooldown && arm_cooldown && now_ms > 0 && self.cooldown_duration_ms > 0 {
            let until = now_ms + i64::from(self.cooldown_duration_ms);
            self.cooldown_until_ms.store(until, Ordering::Relaxed);
            Some(self.cooldown_duration_ms)
        } else {
            None
        };

        let spoken_secret_hit = redactions.iter().any(|k| {
            matches!(
                k,
                RedactionKind::Password
                    | RedactionKind::PinOrOtp
                    | RedactionKind::PaymentCard
                    | RedactionKind::Ssn
                    | RedactionKind::SpelledSecret
                    | RedactionKind::IsolatedDigits
                    | RedactionKind::CustomRule
            )
        });

        // Quarantine entire utterance from cloud egress if very little non-redacted prose remains.
        let non_redacted_words = working
            .split_whitespace()
            .filter(|w| !w.starts_with("[REDACTED:"))
            .count();
        let quarantine_utterance = !redactions.is_empty() && non_redacted_words <= 4;

        GuardVerdict {
            text: GuardedText::__new_from_speech_guard(working, redactions),
            quarantine_utterance,
            scrub_disk_audio: self.scrub_audio_on_secret && spoken_secret_hit,
            arm_cooldown_ms: armed_ms,
        }
    }
}

fn push_unique(vec: &mut Vec<RedactionKind>, kind: RedactionKind) {
    if !vec.contains(&kind) {
        vec.push(kind);
    }
}

fn redact_after_cue(text: &str, cue_end: usize, kind: RedactionKind) -> String {
    let prefix = text[..cue_end].trim_end();
    // Stop redaction only at a clear sentence boundary followed by normal prose if long,
    // otherwise mask through the end of the utterance for safety.
    let remainder = &text[cue_end..];
    if let Some(period_offset) = remainder.find(". ") {
        let tail = &remainder[period_offset + 1..];
        format!("{prefix} {}.{}", kind.placeholder(), tail)
    } else {
        format!("{prefix} {}", kind.placeholder())
    }
}

fn spoken_word_digits(token_lower: &str) -> Option<&'static str> {
    match token_lower {
        "zero" | "oh" | "naught" => Some("0"),
        "one" => Some("1"),
        "two" => Some("2"),
        "three" => Some("3"),
        "four" => Some("4"),
        "five" => Some("5"),
        "six" => Some("6"),
        "seven" => Some("7"),
        "eight" => Some("8"),
        "nine" => Some("9"),
        _ => None,
    }
}

fn is_nato_or_spelling_token(token_lower: &str) -> bool {
    if token_lower.len() == 1 && token_lower.chars().all(|c| c.is_ascii_alphanumeric()) {
        // Ignore normal English words "a" and "i" unless surrounded by other spelling tokens;
        // handled by requiring >= 5 consecutive spelling tokens.
        return true;
    }
    matches!(
        token_lower,
        "alpha"
            | "bravo"
            | "charlie"
            | "delta"
            | "echo"
            | "foxtrot"
            | "golf"
            | "hotel"
            | "india"
            | "juliet"
            | "kilo"
            | "lima"
            | "mike"
            | "november"
            | "oscar"
            | "papa"
            | "quebec"
            | "romeo"
            | "sierra"
            | "tango"
            | "uniform"
            | "victor"
            | "whiskey"
            | "xray"
            | "x-ray"
            | "yankee"
            | "zulu"
            | "uppercase"
            | "lowercase"
            | "capital"
            | "exclamation"
            | "mark"
            | "point"
            | "underscore"
            | "hyphen"
            | "dash"
            | "asterisk"
            | "ampersand"
            | "hashtag"
            | "dollar"
            | "percent"
    )
}

fn scrub_spoken_digits_and_spelling(input: &str) -> Option<(String, RedactionKind)> {
    #[derive(Clone)]
    struct Span {
        start: usize,
        end: usize,
        clean_lower: String,
    }

    let mut spans: Vec<Span> = Vec::new();
    let mut byte_idx = 0;
    for part in input.split_inclusive(char::is_whitespace) {
        let trimmed = part.trim_end_matches(char::is_whitespace);
        if !trimmed.is_empty() {
            let clean: String = trimmed
                .trim_matches(|c: char| c.is_ascii_punctuation() && c != '-')
                .to_ascii_lowercase();
            spans.push(Span {
                start: byte_idx,
                end: byte_idx + trimmed.len(),
                clean_lower: clean,
            });
        }
        byte_idx += part.len();
    }

    // Check 1: Consecutive spoken digit sequences (handling "double X" / "triple X" / raw digits).
    let mut i = 0;
    while i < spans.len() {
        let mut digits = String::new();
        let mut j = i;
        while j < spans.len() {
            let w = spans[j].clean_lower.as_str();
            if w == "double" && j + 1 < spans.len() {
                if let Some(d) = spoken_word_digits(&spans[j + 1].clean_lower) {
                    digits.push_str(d);
                    digits.push_str(d);
                    j += 2;
                    continue;
                }
            }
            if w == "triple" && j + 1 < spans.len() {
                if let Some(d) = spoken_word_digits(&spans[j + 1].clean_lower) {
                    digits.push_str(d);
                    digits.push_str(d);
                    digits.push_str(d);
                    j += 2;
                    continue;
                }
            }
            if let Some(d) = spoken_word_digits(w) {
                digits.push_str(d);
                j += 1;
                continue;
            }
            if !w.is_empty() && w.len() <= 4 && w.chars().all(|c| c.is_ascii_digit()) {
                digits.push_str(w);
                j += 1;
                continue;
            }
            break;
        }

        let token_run = j - i;
        if digits.len() >= 13 && digits.len() <= 19 && passes_luhn(&digits) {
            let mut out = String::with_capacity(input.len());
            out.push_str(&input[..spans[i].start]);
            out.push_str(RedactionKind::PaymentCard.placeholder());
            out.push_str(&input[spans[j - 1].end..]);
            return Some((out, RedactionKind::PaymentCard));
        }
        if digits.len() == 9 && token_run >= 3 {
            let mut out = String::with_capacity(input.len());
            out.push_str(&input[..spans[i].start]);
            out.push_str(RedactionKind::Ssn.placeholder());
            out.push_str(&input[spans[j - 1].end..]);
            return Some((out, RedactionKind::Ssn));
        }
        if token_run >= 6 && digits.len() >= 6 {
            let mut out = String::with_capacity(input.len());
            out.push_str(&input[..spans[i].start]);
            out.push_str(RedactionKind::PinOrOtp.placeholder());
            out.push_str(&input[spans[j - 1].end..]);
            return Some((out, RedactionKind::PinOrOtp));
        }

        i = if j > i { j } else { i + 1 };
    }

    // Check 2: Spelled-out / NATO secret run (>= 5 consecutive spelling/digit tokens).
    let mut k = 0;
    while k < spans.len() {
        let mut m = k;
        let mut has_explicit_marker = false;
        while m < spans.len() {
            let w = spans[m].clean_lower.as_str();
            let is_digit = spoken_word_digits(w).is_some()
                || (w.len() == 1 && w.chars().all(|c| c.is_ascii_digit()));
            let is_spell = is_nato_or_spelling_token(w);
            if matches!(
                w,
                "uppercase"
                    | "lowercase"
                    | "capital"
                    | "exclamation"
                    | "underscore"
                    | "asterisk"
                    | "alpha"
                    | "bravo"
                    | "charlie"
                    | "delta"
                    | "quebec"
                    | "whiskey"
                    | "zulu"
            ) {
                has_explicit_marker = true;
            }
            if is_digit || is_spell {
                m += 1;
            } else {
                break;
            }
        }
        if m - k >= 5 && has_explicit_marker {
            let mut out = String::with_capacity(input.len());
            out.push_str(&input[..spans[k].start]);
            out.push_str(RedactionKind::SpelledSecret.placeholder());
            out.push_str(&input[spans[m - 1].end..]);
            return Some((out, RedactionKind::SpelledSecret));
        }
        k = if m > k { m } else { k + 1 };
    }

    None
}

fn passes_luhn(s: &str) -> bool {
    let digits: Vec<u32> = s.chars().filter_map(|c| c.to_digit(10)).collect();
    if !(13..=19).contains(&digits.len()) {
        return false;
    }
    if digits.iter().all(|&d| d == digits[0]) {
        return false;
    }
    let mut sum = 0;
    let mut double = false;
    for &d in digits.iter().rev() {
        let mut val = d;
        if double {
            val *= 2;
            if val > 9 {
                val -= 9;
            }
        }
        sum += val;
        double = !double;
    }
    sum % 10 == 0
}

fn scrub_high_entropy_tokens(input: &str) -> Option<String> {
    let mut changed = false;
    let mut out_parts: Vec<String> = Vec::new();
    for token in input.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | '.' | ';' | ')' | '('));
        if trimmed.len() >= 28
            && !trimmed.starts_with("http://")
            && !trimmed.starts_with("https://")
            && !trimmed.starts_with("obsidian://")
            && !trimmed.starts_with("[REDACTED:")
            && !trimmed.contains('/')
            && has_secret_character_mix(trimmed)
            && shannon_entropy(trimmed) >= 4.2
        {
            changed = true;
            out_parts.push(RedactionKind::ApiKeyOrToken.placeholder().to_string());
        } else {
            out_parts.push(token.to_string());
        }
    }
    if changed {
        Some(out_parts.join(" "))
    } else {
        None
    }
}

fn has_secret_character_mix(s: &str) -> bool {
    let has_upper = s.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = s.chars().any(|c| c.is_ascii_lowercase());
    let has_digit = s.chars().any(|c| c.is_ascii_digit());
    has_upper && has_lower && has_digit
}

fn shannon_entropy(s: &str) -> f32 {
    let mut counts = [0u32; 128];
    let mut total = 0u32;
    for b in s.bytes() {
        if (b as usize) < 128 {
            counts[b as usize] += 1;
            total += 1;
        }
    }
    if total == 0 {
        return 0.0;
    }
    let total_f = total as f32;
    let mut entropy = 0.0f32;
    for &c in &counts {
        if c > 0 {
            let p = (c as f32) / total_f;
            entropy -= p * p.log2();
        }
    }
    entropy
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn redacts_spoken_pin_otp_and_passwords_ac031() {
        let guard = SpeechGuard::default();

        let v1 = guard.sanitize_final("Hold on, my PIN is four eight two nine", 1_000);
        assert!(v1.text.has_redactions());
        assert!(!v1.text.as_str().contains("four eight"));
        assert!(v1.text.as_str().contains("[REDACTED:PIN]"));
        assert!(v1.scrub_disk_audio);

        guard.clear_cooldown();
        let v2 = guard.sanitize_final("verification code seven three nine one zero four", 2_000);
        assert!(!v2.text.as_str().contains("seven three"));
        assert!(v2.text.as_str().contains("[REDACTED:PIN]"));

        guard.clear_cooldown();
        let v3 = guard.sanitize_final("the wifi password is correct horse battery staple", 3_000);
        assert!(!v3.text.as_str().contains("correct horse"));
        assert!(v3.text.as_str().contains("[REDACTED:PASSWORD]"));

        guard.clear_cooldown();
        let v4 = guard.sanitize_final(
            "capital B seven exclamation mark lowercase q nine alpha",
            4_000,
        );
        assert!(v4.text.as_str().contains("[REDACTED:SPELLED_SECRET]"));
    }

    #[test]
    fn redacts_cards_ssn_and_api_keys_while_preserving_benign_numbers_ac032() {
        let guard = SpeechGuard::default();

        let card = guard.sanitize_final("Pay with 4532 0151 1283 0366 please", 0);
        assert!(card.text.as_str().contains("[REDACTED:CARD]"));
        assert!(!card.text.as_str().contains("4532"));

        let ssn = guard.sanitize_final("SSN 123-45-6789 on file", 0);
        assert!(ssn.text.as_str().contains("[REDACTED:SSN]"));

        let key = guard.sanitize_final("Export sk-proj-AbCdEfGhIjKlMnOpQrStUv123456 now", 0);
        assert!(key.text.as_str().contains("[REDACTED:API_KEY]"));
        assert!(!key.text.as_str().contains("sk-proj"));

        let benign = guard.sanitize_final(
            "Let's meet at 3:30 for 45 minutes to review the 25 thousand Q3 budget.",
            0,
        );
        assert!(!benign.text.has_redactions());
        assert!(benign.text.as_str().contains("3:30"));
        assert!(benign.text.as_str().contains("25 thousand"));
    }

    #[test]
    fn enforces_8s_sensitive_cooldown_across_pauses_ac033() {
        let guard = SpeechGuard::default();
        let first = guard.sanitize_final("My password is", 10_000);
        assert_eq!(first.arm_cooldown_ms, Some(8_000));

        // 3 seconds later, paused continuation of password dictation is automatically masked!
        let follow_up = guard.sanitize_final("hunter two nine", 13_000);
        assert!(follow_up.quarantine_utterance);
        assert!(follow_up.scrub_disk_audio);
        assert_eq!(follow_up.text.as_str(), "[REDACTED:COOLDOWN]");

        // After 8 seconds expire, normal listening resumes automatically.
        let after = guard.sanitize_final("Mimir, show me Rust release notes", 18_500);
        assert!(!after.text.has_redactions());
    }

    #[test]
    fn executes_under_100_microseconds_median_ac034() {
        let guard = SpeechGuard::default();
        let corpus = [
            "Let's align the Intel Panther Lake Q3 schedule with Kelly and Preston.",
            "Mimir, show me Dioxus desktop tray icon documentation.",
            "Hold on, my PIN is four eight two nine.",
            "Can we check the H1 enablement spreadsheet before Tuesday's sync?",
            "Using key AIzaSyD-99887766554433221100aabbccddeeffg in dev.",
        ];
        let mut durations_ns: Vec<u128> = Vec::with_capacity(100);
        for idx in 0..100 {
            guard.clear_cooldown();
            let sample = corpus[idx % corpus.len()];
            let t0 = Instant::now();
            let _ = guard.sanitize_final(sample, 0);
            durations_ns.push(t0.elapsed().as_nanos());
        }
        durations_ns.sort_unstable();
        let median_us = durations_ns[50] as f64 / 1_000.0;
        assert!(
            median_us < 100.0,
            "Expected median < 100 µs, got {median_us:.2} µs"
        );
    }
}
