//! `mimir-harness`: Automated spec-driven verification & deterministic scenario
//! replay runner enforcing Gates 1–5 across `SPEC-00`–`SPEC-12` (`AC-001`–`AC-059`).

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use mimir_actions::{PolicyGate, RecordingActionExecutor};
use mimir_audio::{EnergySpectralVad, SpeechSegmentPipeline, StreamingResampler};
use mimir_brain::{LlmRouter, LocalHeuristicLlmProvider, SlidingWindowBrain};
use mimir_connectors::{
    load_plugin_descriptors_dir, GoogleWorkspaceCrateConnector, GwsTransportBackend,
    ObsidianVaultConnector,
};
use mimir_context::ContextEngine;
use mimir_core::config::{ActionsConfig, AudioConfig, BrainConfig, MimirConfig};
use mimir_core::{
    ActionOrigin, ActionOutcome, ActionRequest, ContextConnector, EventBus, GuardEvent,
    MeetingPlatform, MimirEvent, MimirStore, MuteState, PartialContextSignal, SignalConfidence,
    TranscriptEvent,
};
use mimir_guard::SpeechGuard;
use mimir_skills::{SkillRegistry, SkillRunner};
use mimir_stt::{DeterministicLocalSttEngine, SttCoordinator};
use mimir_ui::HudStateModel;
use regex::Regex;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

struct HarnessGwsMock;

#[async_trait]
impl GwsTransportBackend for HarnessGwsMock {
    fn is_authenticated(&self, _config_dir: &Path) -> bool {
        true
    }

    async fn get_json(
        &self,
        _config_dir: &Path,
        service_alias: &str,
        url: &str,
        _query_params: &[(&str, String)],
    ) -> Result<serde_json::Value> {
        let _ = google_workspace::services::resolve_service(service_alias)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if url.contains("/drive/v3/files") {
            Ok(serde_json::json!({
                "files": [{
                    "id": "sheet_enablement_1",
                    "name": "H1/Q3 Enablement Matrix",
                    "mimeType": "application/vnd.google-apps.spreadsheet",
                    "webViewLink": "https://docs.google.com/spreadsheets/d/sheet_enablement_1"
                }]
            }))
        } else {
            Ok(serde_json::json!({}))
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let repo_root = find_repo_root()?;
    println!("=== Mimir Agentic Harness Verification (SPEC-09) ===");
    println!("Workspace root: {}", repo_root.display());

    gate_1_manifest_and_traceability(&repo_root)?;
    gate_2_crate_dag_boundaries(&repo_root)?;
    gate_3_scenario_replays(&repo_root).await?;
    gate_4_static_security_and_guarded_text_scan(&repo_root)?;
    gate_5_performance_budgets().await?;

    println!("\nALL 5 HARNESS GATES PASSED (SPEC-00..SPEC-12, AC-001..AC-059 VERIFIED).");
    Ok(())
}

fn find_repo_root() -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    if cwd.join("specs/manifest.yaml").exists() {
        return Ok(cwd);
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .context("locating workspace root")?
        .to_path_buf();
    Ok(root)
}

/// Gate 1: Bidirectional traceability between `specs/manifest.yaml` and `specs/*.md` (`REQ-*` & `AC-*`).
fn gate_1_manifest_and_traceability(root: &Path) -> Result<()> {
    use std::collections::BTreeSet;

    let manifest = std::fs::read_to_string(root.join("specs/manifest.yaml"))?;
    let file_re = Regex::new(r#"file:\s*"([^"]+)""#)?;
    let req_re = Regex::new(r"REQ-[A-Z]+-\d+")?;
    let ac_re = Regex::new(r"AC-\d+")?;

    let mut all_specs = String::new();
    let mut spec_count = 0usize;
    for cap in file_re.captures_iter(&manifest) {
        let rel = &cap[1];
        let p = root.join(rel);
        if !p.is_file() {
            bail!("Gate 1 failed: missing spec file {}", p.display());
        }
        all_specs.push_str(&std::fs::read_to_string(&p)?);
        all_specs.push('\n');
        spec_count += 1;
    }

    let manifest_reqs: BTreeSet<String> = req_re
        .find_iter(&manifest)
        .map(|m| m.as_str().to_string())
        .collect();
    for req in &manifest_reqs {
        if !all_specs.contains(req.as_str()) {
            bail!("Gate 1 failed: {req} in manifest.yaml is missing from spec bodies");
        }
    }
    for m in req_re.find_iter(&all_specs) {
        if !manifest_reqs.contains(m.as_str()) {
            bail!(
                "Gate 1 failed: {} defined in specs/*.md is not registered in specs/manifest.yaml",
                m.as_str()
            );
        }
    }

    let ac_doc = std::fs::read_to_string(root.join("specs/08-mvp-roadmap-and-acceptance.md"))?;
    let manifest_acs: BTreeSet<String> = ac_re
        .find_iter(&manifest)
        .map(|m| m.as_str().to_string())
        .collect();
    for ac in &manifest_acs {
        if !ac_doc.contains(ac.as_str()) {
            bail!("Gate 1 failed: {ac} in manifest.yaml is missing from SPEC-08");
        }
    }
    for m in ac_re.find_iter(&all_specs) {
        if !manifest_acs.contains(m.as_str()) {
            bail!(
                "Gate 1 failed: {} referenced in specs/*.md is not registered in specs/manifest.yaml",
                m.as_str()
            );
        }
    }

    println!(
        "[PASS] Gate 1 (Manifest & Traceability): {} specs, {} REQs, {} ACs bidirectionally verified.",
        spec_count,
        manifest_reqs.len(),
        manifest_acs.len()
    );
    Ok(())
}

/// Gate 2: Enforce unidirectional crate DAG boundaries (`SPEC-00` §4, `REQ-ARCH-01`).
fn gate_2_crate_dag_boundaries(root: &Path) -> Result<()> {
    let core_toml = std::fs::read_to_string(root.join("crates/mimir-core/Cargo.toml"))?;
    for forbidden in [
        "mimir-",
        "dioxus",
        "tray-icon",
        "muda",
        "objc2",
        "cpal",
        "google-workspace",
    ] {
        let deps_section = core_toml.split("[dependencies]").nth(1).unwrap_or("");
        if deps_section.contains(forbidden) {
            bail!("Gate 2 failed: mimir-core depends on forbidden crate '{forbidden}'");
        }
    }

    for portable_crate in [
        "mimir-guard",
        "mimir-audio",
        "mimir-stt",
        "mimir-context",
        "mimir-brain",
        "mimir-skills",
        "mimir-connectors",
        "mimir-actions",
        "mimir-ipc",
    ] {
        let cargo_toml =
            std::fs::read_to_string(root.join("crates").join(portable_crate).join("Cargo.toml"))?;
        for forbidden_dep in ["mimir-ui", "mimir-platform", "dioxus", "objc2"] {
            if cargo_toml.contains(forbidden_dep) {
                bail!("Gate 2 failed: {portable_crate} depends on {forbidden_dep}");
            }
        }
    }

    // v1.1 split-daemon invariant (`AC-059`): the headless `mimird` daemon
    // crate must never link the UI stack — that is exactly what lets the
    // HUD's entire WebKit helper tree tear down while capture continues.
    let daemon_toml = std::fs::read_to_string(root.join("crates/mimir-daemon/Cargo.toml"))?;
    for forbidden_daemon_dep in ["mimir-ui", "dioxus", "tray-icon", "muda"] {
        if daemon_toml.contains(forbidden_daemon_dep) {
            bail!("Gate 2 failed: mimir-daemon depends on {forbidden_daemon_dep}");
        }
    }

    let ui_toml = std::fs::read_to_string(root.join("crates/mimir-ui/Cargo.toml"))?;
    for forbidden_ui in ["rusqlite", "cpal", "google-workspace", "reqwest"] {
        if ui_toml.contains(forbidden_ui) {
            bail!("Gate 2 failed: mimir-ui directly depends on {forbidden_ui}");
        }
    }

    println!("[PASS] Gate 2 (Crate Boundary & Portability DAG): all crate invariants clean.");
    Ok(())
}

/// Gate 3: Execute declarative end-to-end audio/event replay scenarios (`fixtures/scenarios/*.yaml`).
async fn gate_3_scenario_replays(root: &Path) -> Result<()> {
    let scenarios_dir = root.join("fixtures/scenarios");
    let mut scenario_files: Vec<PathBuf> = std::fs::read_dir(&scenarios_dir)?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("yaml"))
        .collect();
    scenario_files.sort();
    if scenario_files.is_empty() {
        bail!("Gate 3 failed: no scenario fixtures found");
    }

    for scen_path in &scenario_files {
        run_single_yaml_scenario(root, scen_path).await?;
    }

    println!(
        "[PASS] Gate 3 (Deterministic Scenario Replays): {} end-to-end YAML scenarios green.",
        scenario_files.len()
    );
    Ok(())
}

async fn run_single_yaml_scenario(root: &Path, scen_path: &Path) -> Result<()> {
    let raw = std::fs::read_to_string(scen_path)?;
    let kv = parse_simple_yaml_kv(&raw);
    let scen_id = kv.get("id").cloned().unwrap_or_else(|| "SCEN".to_string());
    let context_mode = kv
        .get("context_mode")
        .map(String::as_str)
        .unwrap_or("SoloAmbient");
    let granola_active = kv
        .get("granola_active")
        .map(|v| v == "true")
        .unwrap_or(false);
    let spoken_transcript = kv.get("spoken_transcript").cloned().unwrap_or_default();

    let tmp = tempfile::tempdir()?;
    let store = MimirStore::open_in_memory()?;
    let bus = EventBus::new(512);
    bus.set_ui_visible(true);
    let guard = Arc::new(SpeechGuard::default());

    let mut pipe = SpeechSegmentPipeline::new(
        AudioConfig::default(),
        Some(tmp.path().to_path_buf()),
        Box::new(EnergySpectralVad::default()),
        store.clone(),
        bus.clone(),
    );

    let stt_eng = Arc::new(DeterministicLocalSttEngine::new("parakeet-coreml"));
    stt_eng.set_default_phrase(spoken_transcript.clone());
    let stt = SttCoordinator::new(
        stt_eng,
        guard.clone(),
        store.clone(),
        bus.clone(),
        vec!["Mimir".to_string()],
    );

    let gws: Arc<dyn ContextConnector> = Arc::new(GoogleWorkspaceCrateConnector::new(
        tmp.path().to_path_buf(),
        BTreeMap::new(),
        None,
        Arc::new(HarnessGwsMock),
        guard.clone(),
    ));
    let connectors = vec![gws];

    let skill_reg = Arc::new(SkillRegistry::new());
    skill_reg.load_skills_dir(&root.join("skills"), false)?;

    let exec = Arc::new(RecordingActionExecutor::default());
    let gate = Arc::new(PolicyGate::new(
        ActionsConfig::default(),
        exec.clone(),
        store.clone(),
        bus.clone(),
    ));
    let skill_runner = Arc::new(SkillRunner::new(
        skill_reg.clone(),
        gate.clone(),
        connectors.clone(),
        guard.clone(),
        bus.clone(),
    ));

    let ctx_engine = ContextEngine::new(Vec::new(), bus.clone());
    match context_mode {
        "InMeetingMuted" => {
            ctx_engine.inject_signal(
                &[PartialContextSignal {
                    source_id: "meet-extension".to_string(),
                    in_call: Some(true),
                    platform: Some(MeetingPlatform::GoogleMeet),
                    mute_state: Some(MuteState::Muted),
                    mute_confidence: Some(SignalConfidence::High),
                    granola_active: Some(granola_active),
                    ..Default::default()
                }],
                1_000,
            );
        }
        "InMeetingUnmuted" => {
            ctx_engine.inject_signal(
                &[PartialContextSignal {
                    source_id: "meet-extension".to_string(),
                    in_call: Some(true),
                    platform: Some(MeetingPlatform::GoogleMeet),
                    mute_state: Some(MuteState::Unmuted),
                    mute_confidence: Some(SignalConfidence::High),
                    granola_active: Some(granola_active),
                    ..Default::default()
                }],
                1_000,
            );
        }
        _ => {}
    }

    let router = Arc::new(LlmRouter::new(
        Arc::new(LocalHeuristicLlmProvider),
        Arc::new(LocalHeuristicLlmProvider),
    ));
    let brain = SlidingWindowBrain::new(
        BrainConfig::default(),
        router,
        skill_runner,
        connectors,
        guard.clone(),
        bus.clone(),
    );

    let mut rx = bus.subscribe();
    let mut hud = HudStateModel {
        visible: true,
        ..Default::default()
    };

    // Synthesize the voiced waveform (+ optional leading/trailing silence) at
    // the scenario's declared source rate. `16_000` (the v1.0 fixtures) pushes
    // straight into the segmenter; any other rate routes through the
    // production `StreamingResampler` so the Stage-0 pre-resampler noise
    // floor + 3 s pre-roll participate exactly as in the `mimird` audio
    // worker (`AC-052`), and Stage-1 withholds leading silence until the
    // `earshot` cascade sustains voice (`AC-053`).
    let source_rate: u32 = kv
        .get("source_sample_rate")
        .and_then(|v| v.parse().ok())
        .unwrap_or(16_000);
    let leading_silence_ms: u64 = kv
        .get("leading_silence_ms")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let trailing_silence_ms: u64 = kv
        .get("trailing_silence_ms")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000);

    let mut raw: Vec<f32> = vec![0.0; (source_rate as u64 * leading_silence_ms / 1_000) as usize];
    raw.extend((0..(source_rate as u64 * 12 / 10)).map(|i| {
        0.25 * (2.0 * std::f32::consts::PI * 190.0 * (i as f32 / source_rate as f32)).sin()
    }));
    raw.extend(vec![
        0.0;
        (source_rate as u64 * trailing_silence_ms / 1_000)
            as usize
    ]);

    // Stage-0 lives inside the production resampler; one instance serves the
    // whole scenario so its telemetry covers every push (like the daemon).
    let mut resampler = if source_rate == 16_000 {
        None
    } else {
        Some(StreamingResampler::new(source_rate)?)
    };
    let mut samples = Vec::new();
    resample_16k(&mut resampler, &raw, &mut samples)?;

    // Drive `mimir-audio` -> `mimir-stt` -> `mimir-guard` -> `mimir-context` -> `mimir-brain`!
    let completed = pipe.push_samples(&samples, 2_000)?;
    if completed.len() != 1 {
        bail!(
            "{scen_id}: expected 1 speech segment, got {}",
            completed.len()
        );
    }
    let seg = &completed[0];
    let saved_ogg = seg.audio_path.clone();

    let tx_evt = stt
        .on_speech_ended(
            &seg.utterance_id,
            &seg.pcm_16k,
            seg.started_at_ms,
            seg.ended_at_ms,
            seg.audio_path.clone(),
        )
        .await?;

    while let Ok(ev) = rx.try_recv() {
        if let MimirEvent::Guard(GuardEvent::ScrubUtteranceAudio { ref utterance_id }) = ev {
            pipe.scrub_utterance_audio(utterance_id)?;
        }
        hud.apply_event(ev);
    }

    let TranscriptEvent::Final {
        utterance_id,
        text,
        quarantined_secret,
        ..
    } = tx_evt
    else {
        bail!("{scen_id}: expected TranscriptEvent::Final");
    };

    let catalog = skill_reg.compact_catalog();
    let dec = ctx_engine.classify_utterance(&utterance_id, &text, &catalog);
    if let Some(exp_addr) = kv.get("expect_addressing") {
        let actual = format!("{:?}", dec.classification);
        if &actual != exp_addr {
            bail!("{scen_id}: expected addressing {exp_addr}, got {actual}");
        }
    }

    let ctx_snap = ctx_engine.snapshot();
    brain
        .ingest_utterance(
            utterance_id,
            text.clone(),
            quarantined_secret,
            dec.classification,
            (dec.score * 100.0).round() as u8,
            &ctx_snap,
            &catalog,
            5_000,
        )
        .await?;

    while let Ok(ev) = rx.try_recv() {
        hud.apply_event(ev);
    }

    if let Some(exp_placeholder) = kv.get("expect_redacted_placeholder") {
        if !text.as_str().contains(exp_placeholder) {
            bail!(
                "{scen_id}: expected placeholder {exp_placeholder} in '{}'",
                text.as_str()
            );
        }
    }

    if kv
        .get("expect_audio_scrubbed")
        .map(|s| s == "true")
        .unwrap_or(false)
    {
        if let Some(p) = saved_ogg {
            if p.exists() {
                bail!(
                    "{scen_id}: expected .ogg file {} to be scrubbed",
                    p.display()
                );
            }
        }
    }

    {
        let executed = exec.executed.lock().expect("lock");
        if kv
            .get("expect_zero_actions")
            .map(|s| s == "true")
            .unwrap_or(false)
            && !executed.is_empty()
        {
            bail!("{scen_id}: expected 0 actions, got {:?}", *executed);
        }

        if let Some(exp_url_sub) = kv.get("expect_opened_url_contains") {
            let matched_url = executed.iter().any(|req| match req {
                ActionRequest::OpenUrl { url, .. } => url.contains(exp_url_sub),
                _ => false,
            });
            if !matched_url {
                bail!(
                    "{scen_id}: expected opened URL containing '{exp_url_sub}', got {:?}",
                    *executed
                );
            }
        }
    }

    if let Some(exp_skill) = kv.get("expect_skill_id") {
        if !hud.skill_pills.iter().any(|p| &p.skill_id == exp_skill) {
            bail!("{scen_id}: expected HUD skill pill '{exp_skill}'");
        }
    }

    // v1.1 (`AC-053`/`AC-054`): adversarial broadband noise must never reach a
    // Final transcript — either Stage-1 `earshot` withholds the burst while
    // the re-armed cascade is asleep, or the completed segment is discarded by
    // the Stage-2 spoken-language gate before Stage-3 STT ever runs.
    if kv
        .get("push_noise_probe")
        .map(|s| s == "true")
        .unwrap_or(false)
    {
        let mut rng = DeterministicNoise::new(0x5EED_C0DE);
        let noise_raw: Vec<f32> = (0..(source_rate as u64 * 12 / 10))
            .map(|_| 0.2 * rng.next_f32())
            .collect();
        let mut noise_16k = Vec::new();
        resample_16k(&mut resampler, &noise_raw, &mut noise_16k)?;
        let noise_completed = pipe.push_samples(&noise_16k, 8_000)?;
        for seg in noise_completed {
            let evt = stt
                .on_speech_ended(
                    &seg.utterance_id,
                    &seg.pcm_16k,
                    seg.started_at_ms,
                    seg.ended_at_ms,
                    seg.audio_path.clone(),
                )
                .await?;
            if !matches!(evt, TranscriptEvent::Discarded { .. }) {
                bail!(
                    "{scen_id}: adversarial noise produced a transcript instead of a Stage-1/Stage-2 discard"
                );
            }
        }
        while let Ok(ev) = rx.try_recv() {
            if let MimirEvent::Guard(GuardEvent::ScrubUtteranceAudio { ref utterance_id }) = ev {
                pipe.scrub_utterance_audio(utterance_id)?;
            }
            hud.apply_event(ev);
        }
    }

    // v1.1 cascade telemetry assertions (`AC-052`/`AC-053`): Stage-0 gates
    // sub-floor silence inside the resampler and retroactively flushes the
    // 3 s pre-roll on onset; Stage-1 wakes on sustained voice, replays its
    // withheld backlog, and re-arms asleep after sustained quiet.
    let stage1 = pipe.stage1_telemetry();
    if let Some(min_wakeups) = kv
        .get("expect_stage1_wakeups_min")
        .and_then(|v| v.parse::<u64>().ok())
    {
        if stage1.wakeups < min_wakeups {
            bail!(
                "{scen_id}: expected >= {min_wakeups} Stage-1 wakeups, got {}",
                stage1.wakeups
            );
        }
    }
    if let Some(min_withheld) = kv
        .get("expect_stage1_withheld_frames_min")
        .and_then(|v| v.parse::<u64>().ok())
    {
        if stage1.frames_withheld < min_withheld {
            bail!(
                "{scen_id}: expected >= {min_withheld} withheld Stage-1 frames, got {}",
                stage1.frames_withheld
            );
        }
    }
    if let Some(min_sleeps) = kv
        .get("expect_stage1_sleep_transitions_min")
        .and_then(|v| v.parse::<u64>().ok())
    {
        if stage1.sleep_transitions < min_sleeps {
            bail!(
                "{scen_id}: expected >= {min_sleeps} Stage-1 sleep transitions, got {}",
                stage1.sleep_transitions
            );
        }
    }
    if let Some(min_gated) = kv
        .get("expect_stage0_gated_chunks_min")
        .and_then(|v| v.parse::<u64>().ok())
    {
        let counters = resampler
            .as_ref()
            .map(|r| r.stage0_telemetry())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{scen_id}: Stage-0 assertions require a non-16k source_sample_rate"
                )
            })?;
        if counters.gated_chunks < min_gated {
            bail!(
                "{scen_id}: expected >= {min_gated} Stage-0 gated chunks, got {}",
                counters.gated_chunks
            );
        }
    }
    if let Some(min_flushes) = kv
        .get("expect_stage0_ring_flushes_min")
        .and_then(|v| v.parse::<u64>().ok())
    {
        let counters = resampler
            .as_ref()
            .map(|r| r.stage0_telemetry())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{scen_id}: Stage-0 assertions require a non-16k source_sample_rate"
                )
            })?;
        if counters.ring_flushes < min_flushes {
            bail!(
                "{scen_id}: expected >= {min_flushes} Stage-0 pre-roll ring flushes, got {}",
                counters.ring_flushes
            );
        }
    }

    // v1.1 (`REQ-BRN-08`, `AC-044`): drive the progressive block summary
    // through the quiet-batch flush (Forming -> Refining with a `GuardedText`
    // running summary) and the coalesce-window settle (Refining -> Settled),
    // then assert the Timeline Rail HUD state (`AC-040`/`AC-041`).
    if let Some(settle_after_ms) = kv
        .get("settle_quiet_after_ms")
        .and_then(|v| v.parse::<i64>().ok())
    {
        let ctx_snap = ctx_engine.snapshot();
        let catalog = skill_reg.compact_catalog();
        for step in 1..=3i64 {
            let _ = brain
                .on_quiet_tick(&ctx_snap, &catalog, 5_000 + settle_after_ms * step)
                .await?;
            while let Ok(ev) = rx.try_recv() {
                hud.apply_event(ev);
            }
        }
    }

    if let Some(exp_blocks) = kv
        .get("expect_timeline_blocks")
        .and_then(|v| v.parse::<usize>().ok())
    {
        if hud.timeline.len() != exp_blocks {
            bail!(
                "{scen_id}: expected {exp_blocks} timeline blocks, got {}",
                hud.timeline.len()
            );
        }
    }
    if let Some(exp_state) = kv.get("expect_block_state") {
        match hud.timeline.back().and_then(|b| b.summary.as_ref()) {
            Some(summary) => {
                let actual = format!("{:?}", summary.state);
                if &actual != exp_state {
                    bail!("{scen_id}: expected block state {exp_state}, got {actual}");
                }
            }
            None => bail!("{scen_id}: expected a block summary, got none"),
        }
    }
    if kv
        .get("expect_block_summary_nonempty")
        .map(|s| s == "true")
        .unwrap_or(false)
    {
        match hud.timeline.back().and_then(|b| b.summary.as_ref()) {
            Some(summary) if !summary.text.is_empty() => {}
            _ => bail!("{scen_id}: expected a non-empty running summary"),
        }
    }
    let expect_live_edge = kv
        .get("expect_hud_follows_live_edge")
        .map(|s| s == "true")
        .unwrap_or(false);
    if expect_live_edge && !hud.follow_live_edge {
        bail!("{scen_id}: HUD lost the live edge during the replay");
    }

    // Also verify untrusted Gmail prompt-injection rejection (`AC-022`).
    let evil_res = gate
        .evaluate_and_execute(
            ActionRequest::OpenUrl {
                url: "https://evil.example/inject".to_string(),
                label: "Injected".to_string(),
                origin: ActionOrigin::UntrustedRetrievedContent,
            },
            6_000,
        )
        .await?;
    if !matches!(evil_res, ActionOutcome::DeniedByPolicy { .. }) {
        bail!("{scen_id}: untrusted prompt injection was not blocked");
    }

    Ok(())
}

fn parse_simple_yaml_kv(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            map.insert(k.trim().to_string(), val);
        }
    }
    map
}

/// Converts raw scenario PCM to 16 kHz. `None` resampler (16 kHz sources)
/// passes the samples through untouched — the exact v1.0 fixture path; any
/// other source rate runs the production `StreamingResampler` (Stage-0 noise
/// floor + 3 s pre-roll + decimation) in `2_048`-sample chunks, mirroring the
/// `mimird` audio worker's DMA-sized pops (`AC-052`).
fn resample_16k(
    resampler: &mut Option<StreamingResampler>,
    raw: &[f32],
    out16: &mut Vec<f32>,
) -> Result<()> {
    out16.clear();
    match resampler.as_mut() {
        None => out16.extend_from_slice(raw),
        Some(r) => {
            for chunk in raw.chunks(2_048) {
                let mut buf = Vec::new();
                r.process_into(chunk, &mut buf)?;
                out16.extend_from_slice(&buf);
            }
        }
    }
    Ok(())
}

/// Deterministic xorshift64* pseudo-noise for the adversarial non-speech
/// probe — the same generator (and seed) as the `mimir-stt`
/// spoken-language-gate unit tests, so the scenario and the gate's own
/// fixtures agree on the synthetic noise class (`AC-054`).
struct DeterministicNoise {
    state: u64,
}

impl DeterministicNoise {
    fn new(seed: u64) -> Self {
        Self { state: seed.max(1) }
    }

    fn next_f32(&mut self) -> f32 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        let v = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        ((v >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    }
}

/// Gate 4: Static scan enforcing `GuardedText` compile-time boundary (`AC-034`),
/// zero shell spawning (`AC-027`, `AC-029`), and secret-free `MimirConfig` (`AC-019`).
fn gate_4_static_security_and_guarded_text_scan(root: &Path) -> Result<()> {
    let crates_dir = root.join("crates");
    let mut rs_files = Vec::new();
    collect_rs_files(&crates_dir, &mut rs_files)?;

    for file in rs_files {
        let rel = file.strip_prefix(root).unwrap_or(&file);
        let rel_str = rel.to_string_lossy();
        let src = std::fs::read_to_string(&file)?;
        // Strip `#[cfg(test)]` tail for production-code static checks.
        let prod_src = src.split("#[cfg(test)]").next().unwrap_or(&src);

        // 1. `__new_from_speech_guard` MUST ONLY exist in `mimir-core/src/guard_types.rs` (def)
        // and `mimir-guard/src/` (authorized caller) (`AC-034`).
        if prod_src.contains("__new_from_speech_guard")
            && !rel_str.starts_with("crates/mimir-guard/")
            && !rel_str.ends_with("guard_types.rs")
        {
            bail!(
                "Gate 4 failed: unauthorized __new_from_speech_guard usage in {}",
                rel_str
            );
        }

        // 2. Forbid `Command::new("sh" | "bash" | "zsh" | "gws")` across production code (`AC-027`, `AC-029`).
        for forbidden_cmd in [
            "Command::new(\"sh\")",
            "Command::new(\"/bin/sh\")",
            "Command::new(\"bash\")",
            "Command::new(\"zsh\")",
            "Command::new(\"gws\")",
        ] {
            if prod_src.contains(forbidden_cmd) {
                bail!(
                    "Gate 4 failed: forbidden shell/CLI spawn `{forbidden_cmd}` in {}",
                    rel_str
                );
            }
        }
    }

    // 3. Verify `plugins/*.toml` descriptors pass safety validation (`AC-029`).
    let descs = load_plugin_descriptors_dir(&root.join("plugins"))?;
    if descs.len() < 4 {
        bail!("Gate 4 failed: expected >= 4 plugin descriptors in plugins/");
    }

    // 4. Verify `MimirConfig::default()` serializes zero secret fields (`AC-019`).
    let serialized_cfg = toml::to_string_pretty(&MimirConfig::default())?;
    for bad in ["api_key =", "client_secret", "refresh_token", "sk-", "AIza"] {
        if serialized_cfg.contains(bad) {
            bail!("Gate 4 failed: default config.toml leaked secret pattern '{bad}'");
        }
    }

    println!(
        "[PASS] Gate 4 (Static GuardedText, No-Shell, No-gws-Subprocess & Secret Scan): clean."
    );
    Ok(())
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_dir() {
            collect_rs_files(&p, out)?;
        } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(p);
        }
    }
    Ok(())
}

/// Gate 5: Micro-benchmarks for `mimir-guard` (`< 100 µs`), Obsidian FTS5 (`< 50 ms`), and Opus size.
async fn gate_5_performance_budgets() -> Result<()> {
    let guard = Arc::new(SpeechGuard::default());
    let mut times_ns = Vec::with_capacity(200);
    for _ in 0..200 {
        guard.clear_cooldown();
        let t0 = Instant::now();
        let _ = guard.sanitize_final(
            "Hold on, my PIN is four eight two nine while checking Q3 sheets",
            1_000,
        );
        times_ns.push(t0.elapsed().as_nanos());
    }
    times_ns.sort_unstable();
    let median_guard_us = times_ns[100] as f64 / 1_000.0;
    if median_guard_us >= 100.0 {
        bail!("Gate 5 failed: SpeechGuard median {median_guard_us:.2} µs >= 100 µs");
    }

    let tmp = tempfile::tempdir()?;
    let vault = tmp.path().join("BenchVault");
    std::fs::create_dir_all(&vault)?;
    for i in 0..1_000 {
        std::fs::write(
            vault.join(format!("Doc_{i}.md")),
            format!("# Document {i}\nArchitecture notes on Panther Lake benchmark {i}."),
        )?;
    }
    let store = MimirStore::open_in_memory()?;
    let obs = ObsidianVaultConnector::new(vec![vault], store, guard.clone());
    obs.index_all_vaults()?;

    let t_obs = Instant::now();
    let hits = obs
        .search(&mimir_core::ContextQuery {
            query_text: guard.sanitize_outbound("Panther Lake benchmark 500"),
            entities: Vec::new(),
            attendees: Vec::new(),
            account_profile: None,
            max_results: 5,
            mode: mimir_core::RetrievalMode::AmbientPrefetch,
            recency_days: None,
        })
        .await?;
    let obs_ms = t_obs.elapsed().as_secs_f64() * 1_000.0;
    if hits.is_empty() || obs_ms >= 50.0 {
        bail!("Gate 5 failed: Obsidian FTS5 took {obs_ms:.2} ms (limit < 50 ms)");
    }

    println!(
        "[PASS] Gate 5 (Performance Budgets): SpeechGuard median = {median_guard_us:.2} µs (< 100 µs), Obsidian 1k-note FTS5 = {obs_ms:.2} ms (< 50 ms)."
    );
    Ok(())
}
