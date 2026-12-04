---
id: SPEC-11
title: Spoken-Secret, PIN & Credential Redaction Guard
status: approved
phase: mvp
depends_on:
  - SPEC-00
  - SPEC-01
  - SPEC-02
crates:
  - mimir-core
  - mimir-guard
  - mimir-stt
  - mimir-audio
acceptance_criteria:
  - AC-031
  - AC-032
  - AC-033
  - AC-034
---

# SPEC-11: Spoken-Secret, PIN & Credential Redaction Guard

## 1. Purpose

Because Mimir runs continuously across your workday, your microphone will inevitably overhear sensitive personal or work secrets unrelated to meeting assistance — such as reading a **PIN number**, **password**, **2FA/OTP verification code**, **credit card / CVV**, **SSN**, or **API key** aloud on a phone call or in person.

`SPEC-11` establishes a mandatory, **ultra-low-power, deterministic Rust safeguard (`mimir-guard`)** placed directly at the **egress boundary of the local speech processor (`mimir-stt`)** (and echoed as defense-in-depth before any outbound network/browser/MCP call) so sensitive words and numbers **never propagate past STT** into cloud LLMs, external search URLs, MCP tools, logs, or unredacted disk archives.

---

## 2. Requirements

- `REQ-GRD-01` (**Compile-Time Chokepoint**): `TranscriptEvent::Partial` and `TranscriptEvent::Final` MUST carry `GuardedText` — an opaque newtype in `mimir-core` that can ONLY be constructed by passing raw STT text through `mimir-guard::SpeechGuard::sanitize(...)`. No downstream crate (`mimir-brain`, `mimir-skills`, `mimir-connectors`, `mimir-actions`, `mimir-ui`, SQLite) can receive unscreened STT text.
- `REQ-GRD-02` (**Ultra-Low Power & Sub-100 µs Latency**): The guard MUST use deterministic, single-pass pure-Rust algorithms (`aho-corasick` automaton + linear-time `regex::RegexSet` DFA + lightweight token rules) with **zero neural/LLM inference**, executing in **< 100 µs per utterance** (~0% CPU and battery overhead).
- `REQ-GRD-03` (**Spoken-Secret & Digit Coverage**): The guard MUST normalize spoken number words (e.g., `"four eight two nine"` → `"4829"`) during scanning and redact spoken/written **passwords, passphrases, PINs, 2FA/OTP codes, payment cards, SSNs, spelled-out secrets, and API keys/tokens**.
- `REQ-GRD-04` (**Sensitive Cooldown & Disk Audio Scrub**): When a high-confidence credential/PIN/card trigger fires, Mimir MUST:
  1. Enter a short **Sensitive Cooldown Window** (default `8 seconds`) so multi-breath passwords or paused PIN readouts stay masked across partial/final chunk boundaries.
  2. Automatically **unlink/purge (or skip committing) the corresponding `.ogg` disk audio segment** (`SPEC-01`) by default (`scrub_audio_on_secret = true`) so spoken secrets do not remain recorded on disk either.
- `REQ-GRD-05` (**Outbound Egress Defense-in-Depth**): The exact same secret/API-key scrubber MUST run on typed user prompts and retrieved connector snippets before any text leaves the process (cloud LLM calls, MCP requests, or `OpenUrl` search strings).

---

## 3. Chokepoint Architecture & Compile-Time Enforcement

```mermaid
flowchart LR
    MIC["Pinned Mic"] --> VAD["Silero VAD"]
    VAD --> STT["Local STT (mimir-stt)<br/>100% On-Device"]
    VAD -. "provisional .ogg" .-> DISK["Opus Segment Writer"]

    STT -->|"raw &str (private)"| GUARD["mimir-guard<br/>(< 100 µs Aho-Corasick + DFA)"]

    GUARD -- "SecretDetected!" --> SCRUB["Drop / Unlink .ogg Segment<br/>+ Activate 8s Cooldown"]
    SCRUB -.-> DISK

    GUARD -->|"GuardedText (type-enforced)<br/>'[REDACTED:PIN]'"| BUS(("Typed Event Bus"))
    BUS --> BRAIN["mimir-brain (LLM)"]
    BUS --> SKILLS["mimir-skills / Web Search"]
    BUS --> DB[("SQLite mimir.db")]
    BUS --> UI["Popover HUD (Shield Badge)"]
```

### Why `GuardedText` Prevents Accidental Leaks
In Rust, `GuardedText` wraps a `String` whose inner field is private to the guard constructor module:
- `mimir-stt` holds raw `String` internally only long enough to call `guard.sanitize_partial(...)` / `guard.sanitize_final(...)`.
- Every downstream event, SQLite column binder, LLM prompt builder, and URL builder accepts `&GuardedText` — making an unscreened code path a **compile error**, verifiable statically by `mimir-harness`.

---

## 4. Fast, Low-Power Detection Pipeline (4 Deterministic Stages)

All stages run in a single CPU-cache-friendly pass in pure Rust (`no-backtracking` guaranteed):

### Stage 1: Spoken-Token Normalizer (Shadow View)
Constructs a lightweight shadow view alongside byte offsets into the original transcript:
- Maps English number words & idioms to digits: `"zero/oh" -> 0`, `"one" -> 1` ... `"nine" -> 9`, `"double seven" -> 77`, `"triple zero" -> 000`, `"twenty four" -> 24`.
- Maps common spoken punctuation/secret tokens: `"dash/hyphen"`, `"underscore"`, `"exclamation point/mark"`, `"at sign"`, `"uppercase/capital"`, `"as in alpha/bravo/..."` (NATO alphabet).

### Stage 2: Cue-Triggered Secret Window (`aho-corasick`)
An `AhoCorasick` state machine scans in $O(n)$ time for credential/PIN lead-in cues:
- **Password / Secret Cues**: `"password is"`, `"my password"`, `"the password"`, `"passcode is"`, `"passphrase is"`, `"login code"`, `"wifi password"`, `"master password"`, `"secret key is"`, `"api key is"`, `"access token is"`, `"seed phrase"`, `"recovery phrase"`.
- **PIN / OTP / Verification Cues**: `"my pin"`, `"pin number"`, `"pin is"`, `"security code"`, `"verification code"`, `"one time code"`, `"auth code"`, `"two factor"`, `"mfa code"`, `"otp is"`, `"cvv is"`, `"security digits"`.
- **Action on Cue Match**: Redacts from the end of the cue to the end of the clause/utterance as `[REDACTED:PASSWORD]` or `[REDACTED:PIN]`, and arms an `8-second` `SensitiveCooldown` timer (with a `[Resume Normal Listening]` quick button in the HUD if you want to clear cooldown early).

### Stage 3: Structural Secret & PII Patterns (`regex::RegexSet` Linear DFA)
Scans both raw text and normalized digit shadow text with zero-backtracking linear DFAs:
- **Payment Cards (`[REDACTED:CARD]`)**: `13–19` consecutive spoken/written digits passing a **Luhn checksum** (eliminates false positives on ordinary numbers/timestamps) or adjacent to `"card number"` / `"expiration"` / `"cvv"`.
- **SSN / Tax ID (`[REDACTED:SSN]`)**: Spoken/written `3-2-4` digit grouping with `"social"` / `"ssn"` / `"tax id"` context or exact spoken `3-2-4` cadence.
- **Isolated Spoken Digit Runs (`[REDACTED:DIGITS]`)**: `>= 6` individually spoken single digits in a row (e.g., `"seven three nine one zero four"` — almost universally a 2FA code, PIN, phone/account number, or key rather than normal prose like `"seven hundred"`).
- **Spelled-Out Character/NATO Secret (`[REDACTED:SPELLED_SECRET]`)**: `>= 5` consecutive single-character/case/symbol/NATO tokens (e.g., `"capital B, seven, exclamation mark, lowercase q, nine"`).
- **API Keys, Tokens & Credentials (`[REDACTED:API_KEY]`)**:
  - Known prefixes: `sk-[A-Za-z0-9_-]{16,}`, `AIza[0-9A-Za-z_-]{35}`, `gh[pousr]_[A-Za-z0-9]{20,}`, `github_pat_...`, `glpat-...`, `xox[baprs]-...`, `AKIA[0-9A-Z]{16}`, `eyJ[A-Za-z0-9_-]+\.eyJ...` (JWT), `Bearer\s+\S+`, `-----BEGIN [A-Z ]+ PRIVATE KEY-----`.
  - High-entropy token guard: unbroken mixed-case/digit/symbol strings `>= 24` chars with Shannon entropy `> 4.2 bits/char` (excluding allowlisted `https://` URL paths from known workspace domains).

### Stage 4: Egress Policy & Action Suppression
When `GuardedText.has_redactions() == true`:
1. **Cloud LLM & Connector Quarantine**:
   - If the *entire* utterance was a secret readout (e.g., you answered a phone call and read a 6-digit code), the utterance is marked `QuarantinedSecret` and **not sent to any cloud LLM or external connector at all**.
   - If a long meeting utterance contained an incidental redacted span, only the `[REDACTED:*]` placeholder string exists in `GuardedText`.
2. **Skill & URL Protection**: `show-me-web-search` (`"Mimir, show me..."`) refuses to open a browser search if the extracted `{query}` contains a `[REDACTED:*]` token or matches an API key pattern.
3. **Audio Segment Scrub**: Emits `GuardEvent::ScrubUtteranceAudio { utterance_id }`, instructing `mimir-audio` to discard/unlink the `.ogg` file immediately.

---

## 5. User Controls & Transparency

- **Subtle HUD Shield Pill**: Whenever a redaction occurs, the Popover HUD displays a calm inline note:  
  `🛡 Redacted sensitive speech ([REDACTED:PIN]) — kept off cloud & disk.`
- **Manual "Incognito / Sensitive Moment" Hotkey**: In addition to Privacy Pause (`SPEC-01`), users can click `[⏸ Pause Mic]` at any time before a sensitive call to drop the mic stream completely at the OS level.
- **Configurable Sensitivity**: Users can add custom sensitive cue phrases (e.g., internal project codenames or passphrase cues) in `config.toml` with zero code changes.

---

## 6. Trait & Type Contracts (`mimir-core` / `mimir-guard`)

```rust
// Conceptual interface contracts (specification only)

#[derive(Clone, Debug, Serialize)]
pub struct GuardedText {
    sanitized: String, // Private field! Only constructible inside mimir_guard
    redactions: Vec<RedactionKind>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum RedactionKind {
    Password,
    PinOrOtp,
    PaymentCard,
    Ssn,
    SpelledSecret,
    ApiKeyOrToken,
    CustomRule,
}

pub struct GuardVerdict {
    pub text: GuardedText,
    pub quarantine_utterance: bool,
    pub scrub_disk_audio: bool,
    pub arm_cooldown_ms: Option<u32>,
}
```

---

## 7. Non-Goals (MVP)

- Running heavy ML/NER transformer models for PII detection on every spoken frame (violates the `< 100 µs` low-power budget; deterministic Aho-Corasick + DFA + spoken-digit normalization covers passwords, PINs, OTPs, cards, SSNs, and API keys at ~1000× lower energy cost).
