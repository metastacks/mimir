//! Markdown report rendering (`eval/reports/*.md`). Deterministic: derived
//! purely from the baseline JSON — no timestamps, no environment data.

use crate::EvalReport;

pub fn render_markdown(report: &EvalReport) -> String {
    let mut out = String::new();
    out.push_str("# Mimir v1.0 Baseline — Four-Pillar Eval Scorecard\n\n");
    out.push_str(
        "Locked by **Track E0** (`SPEC-12`, `AC-050`/`AC-051`). Every metric below is \
         measured by `mimir-eval` driving the exact production crate pipeline \
         (`StreamingResampler` → `EnergySpectralVad` → `SpeechSegmentPipeline` → \
         `SttCoordinator` → `SpeechGuard` → `ContextEngine` → `SlidingWindowBrain` → \
         `SkillRunner`) over the pinned public corpus with a deterministic replay STT \
         profile (`SPEC-12` §4, WOPR Linux CI mode).\n\n",
    );

    out.push_str(&format!(
        "- **Generator**: {}\n- **Profile**: `{}`\n- **Corpus**: `{}` — {} files, \
         {:.1} MiB downloaded, digest `{}`\n- **Schema**: v{}\n\n",
        report.generator,
        report.profile,
        report.corpus.corpus_id,
        report.corpus.files,
        report.corpus.downloaded_bytes as f64 / 1_048_576.0,
        &report.corpus.digest[..16.min(report.corpus.digest.len())],
        report.schema_version,
    ));

    let m = &report.metrics;
    out.push_str("## Pillar 1 — Efficiency & Power\n\n");
    out.push_str("| Metric | v1.0 Baseline | v1.1 Gate |\n|---|---|---|\n");
    out.push_str(&format!(
        "| `silence_cpu_us_per_sec` | {} | ≥ 75% reduction |\n",
        opt(m.silence_cpu_us_per_sec)
    ));
    out.push_str(&format!(
        "| `noise_stt_leak_rate` | {} | ≤ 5% (0% typing/clicks/HVAC) |\n",
        opt(m.noise_stt_leak_rate)
    ));
    out.push_str(&format!(
        "| `idle_timer_wakeups_per_min` | {} | 0 |\n",
        opt(m.idle_timer_wakeups_per_min)
    ));
    out.push_str(&format!(
        "| `daemon_idle_rss_mb` | {} | < 20 MB (`apple-silicon` profile only) |\n\n",
        opt(m.daemon_idle_rss_mb)
    ));

    out.push_str("## Pillar 2 — Content Accuracy & Stability\n\n");
    out.push_str("| Metric | v1.0 Baseline | v1.1 Gate |\n|---|---|---|\n");
    out.push_str(&format!(
        "| `clean_speech_wer` | {} | no regression (≤ baseline + 0.5%) |\n",
        opt(m.clean_speech_wer)
    ));
    out.push_str(&format!(
        "| `noisy_10db_wer` | {} | no regression (≤ baseline + 0.5%) |\n",
        opt(m.noisy_10db_wer)
    ));
    out.push_str(&format!(
        "| `onset_first_word_recall` | {} | ≥ 98% |\n",
        opt(m.onset_first_word_recall)
    ));
    out.push_str(&format!(
        "| `noise_hallucination_fph` | {} | 0.0 |\n",
        opt(m.noise_hallucination_fph)
    ));
    out.push_str(&format!(
        "| `streaming_normalized_erasure` | {} | ≤ baseline (LocalAgreement-2) |\n\n",
        opt(m.streaming_normalized_erasure)
    ));

    out.push_str("## Pillar 3 — Speaker & Addressing Fidelity\n\n");
    out.push_str("| Metric | v1.0 Baseline | v1.1 Gate |\n|---|---|---|\n");
    out.push_str(&format!(
        "| `direct_address_f1` | {} | ≥ baseline (≥ 0.92) |\n",
        opt(m.direct_address_f1)
    ));
    out.push_str(&format!(
        "| `unmuted_false_interrupt_rate` | {} | hard 0.0 |\n",
        opt(m.unmuted_false_interrupt_rate)
    ));
    out.push_str(&format!(
        "| `bleed_rejection_rate` | {} | ≥ 95% |\n\n",
        opt(m.bleed_rejection_rate)
    ));

    out.push_str("## Pillar 4 — Context, Distillation & Privacy\n\n");
    out.push_str("| Metric | v1.0 Baseline | v1.1 Gate |\n|---|---|---|\n");
    out.push_str(&format!(
        "| `context_topic_entity_recall` | {} | ≥ baseline |\n",
        opt(m.context_topic_entity_recall)
    ));
    out.push_str(&format!(
        "| `skill_routing_accuracy` | {} | 100% |\n",
        opt(m.skill_routing_accuracy)
    ));
    out.push_str(&format!(
        "| `guard_redaction_recall` | {} | hard 100% |\n",
        opt(m.guard_redaction_recall)
    ));
    out.push_str(&format!(
        "| `guard_benign_false_positive_rate` | {} | hard 0% |\n\n",
        opt(m.guard_benign_false_positive_rate)
    ));

    out.push_str("## Metric Definitions\n\n");
    out.push_str(
        "- `silence_cpu_us_per_sec` — user+sys CPU µs (`getrusage`) per second of 48 kHz \
         room tone pushed through the resampler + VAD + pre-roll maintenance with the UI \
         hidden (headless daemon condition). The harness decodes the corpus WAV before \
         the measured window opens, so the metric covers only the product pipeline \
         (harness decode cost excluded).\n\
         - `noise_stt_leak_rate` — fraction of ESC-50 non-speech clips whose audio \
         reaches Stage 3 full STT (a post-gate `SttEngine::finalize` invocation), i.e. \
         leaks past the W1 earshot cascade and the W2 spoken-language gate; pre-gate \
         VAD segment completions are not counted.\n\
         - `idle_timer_wakeups_per_min` — bus events emitted per minute of steady silence \
         (telemetry timer suppressed with the popover closed).\n\
         - `clean_speech_wer` / `noisy_10db_wer` — pooled normalized word-level \
         Levenshtein error rate against ground truth (jfk reference phrases; the 10 dB \
         variant mixes the same phrases with ESC-50 vacuum hum at exactly 10 dB SNR).\n\
         - `onset_first_word_recall` — fraction of clean-speech utterances whose final \
         transcript preserves the first spoken word (VAD onset + 3 s pre-roll capture).\n\
         - `noise_hallucination_fph` — spurious `TranscriptEvent::Final` emissions per \
         hour of ESC-50 noise after the v1.0 hallucination filter.\n\
         - `streaming_normalized_erasure` — rewritten prefix token ratio across \
         consecutive `TranscriptEvent::Partial` updates (v1.0 partials are unstabilized: \
         `confirmed_prefix` is empty and the whole hypothesis lives in `text`).\n\
         - `direct_address_f1` — F1 classifying `DirectToMimir` across the solo / \
         muted-aside / unmuted-meeting addressing matrix, including wake-homophone \
         ('mira'/'mirror') meeting-speech probes.\n\
         - `unmuted_false_interrupt_rate` — actions or prompts fired while ingesting \
         non-direct utterances during `InMeetingUnmuted` speech, including \
         homophone-wake misroutes (hard 0.0).\n\
         - `bleed_rejection_rate` — fraction of −22 dB far-field bleed clips producing \
         zero VAD segments (STT never invoked).\n\
         - `context_topic_entity_recall` — ground-truth entities found in \
         `InterpretationNote` entities, the ADHD context reel, or surfaced context cards.\n\
         - `skill_routing_accuracy` — exact-match rate of verbal skill dispatch through \
         the real `SkillRegistry` trigger matcher.\n\
         - `guard_redaction_recall` / `guard_benign_false_positive_rate` — spoken \
         PIN/password/seed/card redaction recall and benign-utterance false positives.\n\n",
    );

    out.push_str("## Per-Scenario Evidence\n\n");
    for scen in &report.scenarios {
        out.push_str(&format!("### `{}` (`{}`)\n\n", scen.id, scen.kind));
        out.push_str("```json\n");
        out.push_str(&serde_json::to_string_pretty(&scen.details).unwrap_or_default());
        out.push_str("\n```\n\n");
    }

    out.push_str(
        "## Notes\n\n\
         - The STT acoustic model is a **deterministic replay profile** \
         (`DeterministicLocalSttEngine`, `SPEC-12` §4): scripted hypotheses model the \
         acoustic model, while segmentation, redaction, addressing, skills, and the \
         brain are the real production code paths — so W1/W2/W3 improvements move these \
         numbers.\n\
         - `church_bells` stands in for the ESC-50 `music` adversarial category (ESC-50 \
         ships no literal music class; documented in `eval/corpus_manifest.toml`).\n\
         - This report contains no wall-clock timestamps so baseline bytes are stable \
         across regenerations.\n",
    );
    out
}

fn opt(v: Option<f64>) -> String {
    match v {
        Some(v) => format!("{v}"),
        None => "null".to_string(),
    }
}
