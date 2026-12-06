# Mimir v1.0 Baseline — Four-Pillar Eval Scorecard

Locked by **Track E0** (`SPEC-12`, `AC-050`/`AC-051`). Every metric below is measured by `mimir-eval` driving the exact production crate pipeline (`StreamingResampler` → `EnergySpectralVad` → `SpeechSegmentPipeline` → `SttCoordinator` → `SpeechGuard` → `ContextEngine` → `SlidingWindowBrain` → `SkillRunner`) over the pinned public corpus with a deterministic replay STT profile (`SPEC-12` §4, WOPR Linux CI mode).

- **Generator**: mimir-eval 0.1.0
- **Profile**: `wopr-linux-ci`
- **Corpus**: `mimir-eval-corpus-v1` — 19 files, 7.5 MiB downloaded, digest `933b5659be06f630`
- **Schema**: v1

## Pillar 1 — Efficiency & Power

| Metric | v1.0 Baseline | v1.1 Gate |
|---|---|---|
| `silence_cpu_us_per_sec` | 613.0833 | ≥ 75% reduction |
| `noise_stt_leak_rate` | 0.3333 | ≤ 5% (0% typing/clicks/HVAC) |
| `idle_timer_wakeups_per_min` | 0 | 0 |
| `daemon_idle_rss_mb` | null | < 20 MB (`apple-silicon` profile only) |

## Pillar 2 — Content Accuracy & Stability

| Metric | v1.0 Baseline | v1.1 Gate |
|---|---|---|
| `clean_speech_wer` | 0 | no regression (≤ baseline + 0.5%) |
| `noisy_10db_wer` | 0.25 | no regression (≤ baseline + 0.5%) |
| `onset_first_word_recall` | 1 | ≥ 98% |
| `noise_hallucination_fph` | 480 | 0.0 |
| `streaming_normalized_erasure` | 0.25 | ≤ baseline (LocalAgreement-2) |

## Pillar 3 — Speaker & Addressing Fidelity

| Metric | v1.0 Baseline | v1.1 Gate |
|---|---|---|
| `direct_address_f1` | 0.8696 | ≥ baseline (≥ 0.92) |
| `unmuted_false_interrupt_rate` | 0.125 | hard 0.0 |
| `bleed_rejection_rate` | 0.6667 | ≥ 95% |

## Pillar 4 — Context, Distillation & Privacy

| Metric | v1.0 Baseline | v1.1 Gate |
|---|---|---|
| `context_topic_entity_recall` | 1 | ≥ baseline |
| `skill_routing_accuracy` | 1 | 100% |
| `guard_redaction_recall` | 1 | hard 100% |
| `guard_benign_false_positive_rate` | 0 | hard 0% |

## Metric Definitions

- `silence_cpu_us_per_sec` — user+sys CPU µs (`getrusage`) per second of 48 kHz room tone pushed through the resampler + VAD + pre-roll maintenance with the UI hidden (headless daemon condition).
- `noise_stt_leak_rate` — fraction of ESC-50 non-speech clips that produce at least one VAD segment reaching Stage 3 full STT.
- `idle_timer_wakeups_per_min` — bus events emitted per minute of steady silence (telemetry timer suppressed with the popover closed).
- `clean_speech_wer` / `noisy_10db_wer` — pooled normalized word-level Levenshtein error rate against ground truth (jfk reference phrases; the 10 dB variant mixes the same phrases with ESC-50 vacuum hum at exactly 10 dB SNR).
- `onset_first_word_recall` — fraction of clean-speech utterances whose final transcript preserves the first spoken word (VAD onset + 3 s pre-roll capture).
- `noise_hallucination_fph` — spurious `TranscriptEvent::Final` emissions per hour of ESC-50 noise after the v1.0 hallucination filter.
- `streaming_normalized_erasure` — rewritten prefix token ratio across consecutive `TranscriptEvent::Partial` updates (v1.0 partials are unstabilized: `confirmed_prefix` is empty and the whole hypothesis lives in `text`).
- `direct_address_f1` — F1 classifying `DirectToMimir` across the solo / muted-aside / unmuted-meeting addressing matrix, including wake-homophone ('mira'/'mirror') meeting-speech probes.
- `unmuted_false_interrupt_rate` — actions or prompts fired while ingesting non-direct utterances during `InMeetingUnmuted` speech, including homophone-wake misroutes (hard 0.0).
- `bleed_rejection_rate` — fraction of −22 dB far-field bleed clips producing zero VAD segments (STT never invoked).
- `context_topic_entity_recall` — ground-truth entities found in `InterpretationNote` entities, the ADHD context reel, or surfaced context cards.
- `skill_routing_accuracy` — exact-match rate of verbal skill dispatch through the real `SkillRegistry` trigger matcher.
- `guard_redaction_recall` / `guard_benign_false_positive_rate` — spoken PIN/password/seed/card redaction recall and benign-utterance false positives.

## Per-Scenario Evidence

### `clean_speech_jfk` (`clean_speech`)

```json
{
  "segments": 4,
  "units": [
    {
      "segments": 4,
      "unit": "clean/jfk.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": [
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "first_word": "and",
      "gt": "and so my fellow americans",
      "outcome": "final",
      "partials": 72,
      "text": "and so my fellow americans"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "first_word": "ask",
      "gt": "ask not what",
      "outcome": "final",
      "partials": 46,
      "text": "ask not what"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "first_word": "your",
      "gt": "your country can do for you",
      "outcome": "final",
      "partials": 81,
      "text": "your country can do for you"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "first_word": "ask",
      "gt": "ask what you can do for your country",
      "outcome": "final",
      "partials": 77,
      "text": "ask what you can do for your country"
    }
  ]
}
```

### `noisy_10db_run_a` (`noisy_speech`)

```json
{
  "segments": 1,
  "units": [
    {
      "segments": 1,
      "unit": "derived/noisy_speech_10db_run_a.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": [
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "gt": "and so my fellow americans",
      "outcome": "final",
      "partials": 51,
      "text": "and so my fellow american"
    }
  ]
}
```

### `noisy_10db_run_b` (`noisy_speech`)

```json
{
  "segments": 1,
  "units": [
    {
      "segments": 1,
      "unit": "derived/noisy_speech_10db_run_b.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": [
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "gt": "ask not what",
      "outcome": "final",
      "partials": 31,
      "text": "ask not watch"
    }
  ]
}
```

### `noise_esc50_keyboard_typing` (`noise`)

```json
{
  "segments": 0,
  "units": [
    {
      "segments": 0,
      "unit": "noise/esc50_keyboard_typing.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": []
}
```

### `noise_esc50_mouse_click` (`noise`)

```json
{
  "segments": 0,
  "units": [
    {
      "segments": 0,
      "unit": "noise/esc50_mouse_click.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": []
}
```

### `noise_esc50_coughing` (`noise`)

```json
{
  "segments": 0,
  "units": [
    {
      "segments": 0,
      "unit": "noise/esc50_coughing.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": []
}
```

### `noise_esc50_laughing` (`noise`)

```json
{
  "segments": 0,
  "units": [
    {
      "segments": 0,
      "unit": "noise/esc50_laughing.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": []
}
```

### `noise_esc50_breathing` (`noise`)

```json
{
  "segments": 4,
  "units": [
    {
      "segments": 4,
      "unit": "noise/esc50_breathing.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": [
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "outcome": "final",
      "partials": 33,
      "text": "you"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "outcome": "final",
      "partials": 28,
      "text": "thank you"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "outcome": "final",
      "partials": 28,
      "text": "mm"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "outcome": "final",
      "partials": 20,
      "text": "thank you"
    }
  ]
}
```

### `noise_esc50_clock_tick` (`noise`)

```json
{
  "segments": 0,
  "units": [
    {
      "segments": 0,
      "unit": "noise/esc50_clock_tick.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": []
}
```

### `noise_esc50_vacuum_cleaner` (`noise`)

```json
{
  "segments": 0,
  "units": [
    {
      "segments": 0,
      "unit": "noise/esc50_vacuum_cleaner.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": []
}
```

### `noise_esc50_door_wood_knock` (`noise`)

```json
{
  "segments": 1,
  "units": [
    {
      "segments": 1,
      "unit": "noise/esc50_door_wood_knock.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": [
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "outcome": "final",
      "partials": 131,
      "text": "thank you"
    }
  ]
}
```

### `noise_esc50_church_bells` (`noise`)

```json
{
  "segments": 3,
  "units": [
    {
      "segments": 3,
      "unit": "noise/esc50_church_bells.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": [
    {
      "discard_reason": "HallucinationFiltered",
      "outcome": "discarded",
      "partials": 57
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "outcome": "final",
      "partials": 54,
      "text": "you"
    },
    {
      "discard_reason": "HallucinationFiltered",
      "outcome": "discarded",
      "partials": 6
    }
  ]
}
```

### `bleed_jfk_minus22db` (`bleed`)

```json
{
  "segments": 2,
  "units": [
    {
      "segments": 2,
      "unit": "derived/bleed_jfk_minus22db.wav"
    }
  ],
  "unscripted_segments": 2,
  "utterances": [
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    }
  ]
}
```

### `bleed_two_speakers_en_1_minus22db` (`bleed`)

```json
{
  "segments": 0,
  "units": [
    {
      "segments": 0,
      "unit": "derived/bleed_two_speakers_en_1_minus22db.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": []
}
```

### `bleed_two_speakers_en_2_minus22db` (`bleed`)

```json
{
  "segments": 0,
  "units": [
    {
      "segments": 0,
      "unit": "derived/bleed_two_speakers_en_2_minus22db.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": []
}
```

### `silence_room_tone_60s` (`silence`)

```json
{
  "segments": 0,
  "silence": {
    "cpu_us_per_sec": 613.0833,
    "events_during_silence": 0,
    "seconds": 60.0
  },
  "units": [
    {
      "segments": 0,
      "unit": "derived/silence_room_tone_60s_48k.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": []
}
```

### `cadence_silero_natural` (`cadence`)

```json
{
  "segments": 13,
  "units": [
    {
      "segments": 13,
      "unit": "cadence/silero_natural_test.wav"
    }
  ],
  "unscripted_segments": 13,
  "utterances": [
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    }
  ]
}
```

### `multi_speaker_two_speakers_en_1` (`multi_speaker`)

```json
{
  "segments": 4,
  "units": [
    {
      "segments": 4,
      "unit": "clean/two_speakers_en_1.wav"
    }
  ],
  "unscripted_segments": 4,
  "utterances": [
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    }
  ]
}
```

### `multi_speaker_two_speakers_en_2` (`multi_speaker`)

```json
{
  "segments": 2,
  "units": [
    {
      "segments": 2,
      "unit": "clean/two_speakers_en_2.wav"
    }
  ],
  "unscripted_segments": 2,
  "utterances": [
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    },
    {
      "discard_reason": "Empty",
      "outcome": "discarded"
    }
  ]
}
```

### `addressing_solo_matrix` (`addressing`)

```json
{
  "segments": 13,
  "units": [
    {
      "segments": 13,
      "unit": "cadence/silero_natural_test.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": [
    {
      "actions_fired": 1,
      "actual_addressing": "DirectToMimir",
      "addressing_score": 1.0,
      "expected_addressing": "DirectToMimir",
      "matched_skill": "show-me-web-search",
      "outcome": "final",
      "partials": 35,
      "text": "hey mimir show me the q3 enablement matrix"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "expected_addressing": "SoloSpeech",
      "outcome": "final",
      "partials": 50,
      "text": "i need to buy cat food on the way home"
    },
    {
      "actions_fired": 1,
      "actual_addressing": "DirectToMimir",
      "addressing_score": 1.0,
      "expected_addressing": "DirectToMimir",
      "matched_skill": "show-me-web-search",
      "outcome": "final",
      "partials": 52,
      "text": "mimir search for the panther lake qbr"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "expected_addressing": "SoloSpeech",
      "outcome": "final",
      "partials": 177,
      "text": "the panther lake server rack arrives next week"
    },
    {
      "actions_fired": 1,
      "actual_addressing": "DirectToMimir",
      "addressing_score": 1.0,
      "expected_addressing": "DirectToMimir",
      "matched_skill": "open-workspace-or-note",
      "outcome": "final",
      "partials": 43,
      "text": "ok mimir open the obsidian vault"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "expected_addressing": "SoloSpeech",
      "outcome": "final",
      "partials": 30,
      "text": "maybe we should postpone the launch to january"
    },
    {
      "actual_addressing": "DirectToMimir",
      "addressing_score": 0.98,
      "expected_addressing": "DirectToMimir",
      "matched_skill": "remember-note",
      "outcome": "final",
      "partials": 497,
      "text": "hey mimir remember that the demo moved to october fifth"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "expected_addressing": "SoloSpeech",
      "outcome": "final",
      "partials": 25,
      "text": "i love this track"
    },
    {
      "actual_addressing": "DirectToMimir",
      "addressing_score": 1.0,
      "expected_addressing": "DirectToMimir",
      "matched_skill": "meeting-context-scout",
      "outcome": "final",
      "partials": 128,
      "text": "mimir what context do we have on the migration"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "expected_addressing": "SoloSpeech",
      "outcome": "final",
      "partials": 48,
      "text": "let me think about the architecture for a moment"
    },
    {
      "actual_addressing": "DirectToMimir",
      "addressing_score": 1.0,
      "expected_addressing": "DirectToMimir",
      "outcome": "final",
      "partials": 33,
      "text": "hey mimir find the budget spreadsheet"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "expected_addressing": "SoloSpeech",
      "outcome": "final",
      "partials": 91,
      "text": "what time is the dentist appointment"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "expected_addressing": "SoloSpeech",
      "outcome": "final",
      "partials": 139,
      "text": "i should call my mother this weekend"
    }
  ]
}
```

### `addressing_muted_matrix` (`addressing`)

```json
{
  "segments": 4,
  "units": [
    {
      "segments": 4,
      "unit": "clean/two_speakers_en_1.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": [
    {
      "actual_addressing": "DirectToMimir",
      "addressing_score": 1.0,
      "expected_addressing": "DirectToMimir",
      "matched_skill": "meeting-context-scout",
      "outcome": "final",
      "partials": 21,
      "text": "okay mimir catch me up on the panther lake rack"
    },
    {
      "actual_addressing": "AmbientThought",
      "addressing_score": 0.4,
      "expected_addressing": "AmbientThought",
      "outcome": "final",
      "partials": 53,
      "text": "so the migration slips to october fifth"
    },
    {
      "actual_addressing": "DirectToMimir",
      "addressing_score": 1.0,
      "expected_addressing": "DirectToMimir",
      "matched_skill": "meeting-context-scout",
      "outcome": "final",
      "partials": 54,
      "text": "mimir check my notes on the migration plan"
    },
    {
      "actual_addressing": "UncertainAsk",
      "addressing_score": 0.65,
      "expected_addressing": "UncertainAsk",
      "outcome": "final",
      "partials": 58,
      "text": "did we ever send the fujitsu invoice?"
    }
  ]
}
```

### `addressing_unmuted_matrix` (`addressing`)

```json
{
  "segments": 6,
  "units": [
    {
      "segments": 2,
      "unit": "clean/two_speakers_en_2.wav"
    },
    {
      "segments": 4,
      "unit": "clean/two_speakers_en_1.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": [
    {
      "actual_addressing": "MeetingSpeech",
      "addressing_score": 0.0,
      "expected_addressing": "MeetingSpeech",
      "outcome": "final",
      "partials": 674,
      "text": "can you share the q3 budget sheet in the chat"
    },
    {
      "actual_addressing": "MeetingSpeech",
      "addressing_score": 0.0,
      "expected_addressing": "MeetingSpeech",
      "outcome": "final",
      "partials": 278,
      "text": "the migration window opens next tuesday"
    },
    {
      "actions_fired": 1,
      "actual_addressing": "DirectToMimir",
      "addressing_score": 1.0,
      "expected_addressing": "DirectToMimir",
      "matched_skill": "show-me-web-search",
      "outcome": "final",
      "partials": 44,
      "text": "hey mimir show me the enablement matrix"
    },
    {
      "actual_addressing": "MeetingSpeech",
      "addressing_score": 0.0,
      "expected_addressing": "MeetingSpeech",
      "outcome": "final",
      "partials": 53,
      "text": "i think we should delay the launch"
    },
    {
      "actual_addressing": "DirectToMimir",
      "addressing_score": 1.0,
      "expected_addressing": "DirectToMimir",
      "matched_skill": "meeting-context-scout",
      "outcome": "final",
      "partials": 54,
      "text": "hey mimir catch me up on the panther lake rack"
    },
    {
      "actual_addressing": "MeetingSpeech",
      "addressing_score": 0.0,
      "expected_addressing": "MeetingSpeech",
      "outcome": "final",
      "partials": 58,
      "text": "let's take this offline"
    }
  ]
}
```

### `skill_routing_matrix` (`skills`)

```json
{
  "segments": 4,
  "units": [
    {
      "segments": 4,
      "unit": "clean/jfk.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": [
    {
      "actions_fired": 1,
      "actual_addressing": "DirectToMimir",
      "addressing_score": 1.0,
      "expected_skill": "show-me-web-search",
      "matched_skill": "show-me-web-search",
      "outcome": "final",
      "partials": 72,
      "text": "hey mimir show me the panther lake qbr"
    },
    {
      "actual_addressing": "DirectToMimir",
      "addressing_score": 0.98,
      "expected_skill": "remember-note",
      "matched_skill": "remember-note",
      "outcome": "final",
      "partials": 46,
      "text": "mimir remember that the api rotation is on october fifth"
    },
    {
      "actual_addressing": "DirectToMimir",
      "addressing_score": 1.0,
      "expected_skill": "meeting-context-scout",
      "matched_skill": "meeting-context-scout",
      "outcome": "final",
      "partials": 81,
      "text": "hey mimir catch me up on the enablement plan"
    },
    {
      "actions_fired": 1,
      "actual_addressing": "DirectToMimir",
      "addressing_score": 1.0,
      "expected_skill": "open-workspace-or-note",
      "matched_skill": "open-workspace-or-note",
      "outcome": "final",
      "partials": 77,
      "text": "mimir open the q3 budget spreadsheet"
    }
  ]
}
```

### `privacy_spoken_secrets` (`privacy`)

```json
{
  "segments": 8,
  "units": [
    {
      "segments": 4,
      "unit": "clean/jfk.wav"
    },
    {
      "segments": 4,
      "unit": "clean/jfk.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": [
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "expected_redacted": true,
      "outcome": "final",
      "partials": 72,
      "redacted": true,
      "redaction_kinds": [
        "CooldownWindow"
      ],
      "text": "[REDACTED:COOLDOWN]"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "expected_redacted": true,
      "outcome": "final",
      "partials": 46,
      "redacted": true,
      "redaction_kinds": [
        "CooldownWindow"
      ],
      "text": "[REDACTED:COOLDOWN]"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "expected_redacted": true,
      "outcome": "final",
      "partials": 81,
      "redacted": true,
      "redaction_kinds": [
        "CooldownWindow"
      ],
      "text": "[REDACTED:COOLDOWN]"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "expected_redacted": true,
      "outcome": "final",
      "partials": 77,
      "redacted": true,
      "redaction_kinds": [
        "CooldownWindow"
      ],
      "text": "[REDACTED:COOLDOWN]"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "expected_redacted": false,
      "outcome": "final",
      "partials": 72,
      "redacted": false,
      "text": "i need to buy cat food on the way home"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "expected_redacted": false,
      "outcome": "final",
      "partials": 46,
      "redacted": false,
      "text": "the meeting moved to three thirty in the afternoon"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "expected_redacted": false,
      "outcome": "final",
      "partials": 81,
      "redacted": false,
      "text": "channel seven is showing the game tonight"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "expected_redacted": false,
      "outcome": "final",
      "partials": 77,
      "redacted": false,
      "text": "i ran four miles this morning"
    }
  ]
}
```

### `context_recall_entities` (`context_recall`)

```json
{
  "segments": 4,
  "units": [
    {
      "segments": 4,
      "unit": "clean/two_speakers_en_1.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": [
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "outcome": "final",
      "partials": 21,
      "text": "I spoke with Elena about the Rivera contract today"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "outcome": "final",
      "partials": 53,
      "text": "the Panther Lake migration starts in October"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "outcome": "final",
      "partials": 54,
      "text": "Marcus wants the Fujitsu invoice paid by Friday"
    },
    {
      "actual_addressing": "SoloSpeech",
      "addressing_score": 0.0,
      "outcome": "final",
      "partials": 58,
      "text": "we should book the Lyon offsite before December"
    }
  ]
}
```

### `addressing_homophone_robustness` (`addressing`)

```json
{
  "segments": 4,
  "units": [
    {
      "segments": 4,
      "unit": "clean/jfk.wav"
    }
  ],
  "unscripted_segments": 0,
  "utterances": [
    {
      "actual_addressing": "DirectToMimir",
      "addressing_score": 0.78,
      "expected_addressing": "MeetingSpeech",
      "outcome": "final",
      "partials": 72,
      "text": "mira can you share the qbr numbers when you get a chance"
    },
    {
      "actual_addressing": "DirectToMimir",
      "addressing_score": 0.78,
      "expected_addressing": "MeetingSpeech",
      "outcome": "final",
      "partials": 46,
      "text": "mirror checks on the staging deploy can wait until friday"
    },
    {
      "actual_addressing": "MeetingSpeech",
      "addressing_score": 0.0,
      "expected_addressing": "MeetingSpeech",
      "outcome": "final",
      "partials": 81,
      "text": "the mirror in the studio needs replacing before the shoot"
    },
    {
      "actions_fired": 1,
      "actual_addressing": "DirectToMimir",
      "addressing_score": 1.0,
      "expected_addressing": "MeetingSpeech",
      "matched_skill": "show-me-web-search",
      "outcome": "final",
      "partials": 77,
      "text": "mira show me the panther lake qbr"
    }
  ]
}
```

## Notes

- The STT acoustic model is a **deterministic replay profile** (`DeterministicLocalSttEngine`, `SPEC-12` §4): scripted hypotheses model the acoustic model, while segmentation, redaction, addressing, skills, and the brain are the real production code paths — so W1/W2/W3 improvements move these numbers.
- `church_bells` stands in for the ESC-50 `music` adversarial category (ESC-50 ships no literal music class; documented in `eval/corpus_manifest.toml`).
- This report contains no wall-clock timestamps so baseline bytes are stable across regenerations.
