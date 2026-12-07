use serde::{Deserialize, Serialize};
use std::fmt;

/// Categories of sensitive speech or credential text scrubbed by `mimir-guard` (`SPEC-11`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RedactionKind {
    Password,
    PinOrOtp,
    PaymentCard,
    Ssn,
    SpelledSecret,
    IsolatedDigits,
    ApiKeyOrToken,
    CooldownWindow,
    CustomRule,
}

impl RedactionKind {
    pub fn placeholder(self) -> &'static str {
        match self {
            Self::Password => "[REDACTED:PASSWORD]",
            Self::PinOrOtp => "[REDACTED:PIN]",
            Self::PaymentCard => "[REDACTED:CARD]",
            Self::Ssn => "[REDACTED:SSN]",
            Self::SpelledSecret => "[REDACTED:SPELLED_SECRET]",
            Self::IsolatedDigits => "[REDACTED:DIGITS]",
            Self::ApiKeyOrToken => "[REDACTED:API_KEY]",
            Self::CooldownWindow => "[REDACTED:COOLDOWN]",
            Self::CustomRule => "[REDACTED:SECRET]",
        }
    }
}

/// Compile-time chokepoint string (`REQ-GRD-01`, `AC-034`).
///
/// The inner `sanitized` field is private and intentionally lacks `From<String>`
/// or `From<&str>`. Only `mimir-guard` invokes `__new_from_speech_guard`, which
/// `mimir-harness` enforces statically across the entire workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardedText {
    sanitized: String,
    redactions: Vec<RedactionKind>,
}

impl GuardedText {
    /// Reserved constructor exclusively for `mimir-guard` (`SPEC-11`).
    #[doc(hidden)]
    pub fn __new_from_speech_guard(sanitized: String, redactions: Vec<RedactionKind>) -> Self {
        Self {
            sanitized,
            redactions,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.sanitized
    }

    pub fn redactions(&self) -> &[RedactionKind] {
        &self.redactions
    }

    pub fn has_redactions(&self) -> bool {
        !self.redactions.is_empty()
    }
}

/// v1.1 (`SPEC-12`, Track `E0`): The empty guarded string — the serde default for
/// optional `v1.1` contract fields (`confirmed_prefix` / `volatile_tail`) so legacy
/// `v1.0` wire-format JSON keeps deserializing. An empty string can never leak a
/// secret, so this default is safe by construction.
impl Default for GuardedText {
    fn default() -> Self {
        Self {
            sanitized: String::new(),
            redactions: Vec::new(),
        }
    }
}

impl fmt::Display for GuardedText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.sanitized)
    }
}

/// Complete decision returned by `mimir-guard` on an utterance or outbound text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardVerdict {
    pub text: GuardedText,
    pub quarantine_utterance: bool,
    pub scrub_disk_audio: bool,
    pub arm_cooldown_ms: Option<u32>,
}
