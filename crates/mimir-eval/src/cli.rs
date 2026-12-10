//! Hand-rolled CLI: `run`, `verify-repeatability`, `compare`, `report`
//! (`REQ-EVL-02`..`REQ-EVL-04`). No clap — a fixed, reviewable surface.

use crate::brain_eval::{
    export_dialogue_from_db, load_all_dialogue_fixtures, load_dialogue_fixture, render_html_report,
    run_dialogue_eval, BrainRunResult, BrainStrategySpec,
};
use crate::corpus::Corpus;
use crate::report::render_markdown;
use crate::runner;
use crate::{find_repo_root, EvalReport, Metrics};
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

pub struct Args {
    pub command: String,
    pub flags: BTreeMap<String, String>,
}

/// Valueless boolean flags.
const BOOL_FLAGS: &[&str] = &["enforce-v11-gates"];

pub fn parse_args(argv: &[String]) -> Result<Args> {
    let mut iter = argv.iter();
    let command = iter
        .next()
        .context(
            "usage: mimir-eval <run|verify-repeatability|compare|report|brain-watch|brain-sweep|export-dialogue> [flags]\n\
                  flags: --corpus <dir> --scenarios <dir> --profile <name> --out <path>\n\
                         --baseline <path> --current <path>\n\
                         --dialogue <file.toml> --dialogues <dir> --strategies <csv> --model <name> --embed <name>\n\
                         --hot-utts <n> --hot-age <secs> --dwell-secs <secs> --confirmations <n> --drift-pct <pct>\n\
                         --html <path> --db <mimir.db> --limit <n>\n\
                         --require-silence-cpu-drop-pct <pct> --require-onset-recall <x>\n\
                         --max-noise-stt-leak <x> --max-erasure-ratio <x> --enforce-v11-gates",
        )?
        .clone();
    let mut flags = BTreeMap::new();
    let mut pending: Option<String> = None;
    for arg in iter {
        if let Some(key) = pending.take() {
            flags.insert(key, arg.clone());
            continue;
        }
        let Some(stripped) = arg.strip_prefix("--") else {
            bail!("unexpected positional argument '{arg}'");
        };
        if BOOL_FLAGS.contains(&stripped) {
            flags.insert(stripped.to_string(), "true".to_string());
        } else if let Some((k, v)) = stripped.split_once('=') {
            flags.insert(k.to_string(), v.to_string());
        } else {
            pending = Some(stripped.to_string());
        }
    }
    if let Some(key) = pending {
        bail!("flag --{key} is missing its value");
    }
    Ok(Args { command, flags })
}

fn flag_f64(args: &Args, name: &str) -> Result<Option<f64>> {
    match args.flags.get(name) {
        Some(v) => v
            .parse::<f64>()
            .with_context(|| format!("parsing --{name} value '{v}'"))
            .map(Some),
        None => Ok(None),
    }
}

fn write_json(path: &std::path::Path, report: &EvalReport) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut buf = serde_json::to_string_pretty(report)?;
    buf.push('\n');
    std::fs::write(path, buf).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

fn print_scorecard(m: &Metrics) {
    println!("  Pillar 1 (efficiency):    silence_cpu_us_per_sec={:?}  noise_stt_leak={:?}  wakeups/min={:?}  rss_mb={:?}", 
        m.silence_cpu_us_per_sec, m.noise_stt_leak_rate, m.idle_timer_wakeups_per_min, m.daemon_idle_rss_mb);
    println!("  Pillar 2 (accuracy):      clean_wer={:?}  noisy_wer={:?}  onset_recall={:?}  hallucination_fph={:?}  erasure={:?}",
        m.clean_speech_wer, m.noisy_10db_wer, m.onset_first_word_recall, m.noise_hallucination_fph, m.streaming_normalized_erasure);
    println!("  Pillar 3 (addressing):    direct_f1={:?}  unmuted_false_interrupt={:?}  bleed_rejection={:?}",
        m.direct_address_f1, m.unmuted_false_interrupt_rate, m.bleed_rejection_rate);
    println!("  Pillar 4 (context/guard): entity_recall={:?}  skill_routing={:?}  redaction_recall={:?}  benign_fp={:?}",
        m.context_topic_entity_recall, m.skill_routing_accuracy, m.guard_redaction_recall, m.guard_benign_false_positive_rate);
}

async fn open_corpus(args: &Args, root: &std::path::Path) -> Result<Corpus> {
    let corpus_dir = args
        .flags
        .get("corpus")
        .cloned()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/mimir-eval-corpus"));
    println!("==> Verifying pinned corpus at {}", corpus_dir.display());
    let corpus = Corpus::open_verify(&corpus_dir)?;
    println!(
        "    {} files, digest {}…",
        corpus.index.files.len(),
        &corpus.digest[..16]
    );
    let _ = root;
    Ok(corpus)
}

fn scenarios_dir(args: &Args, root: &std::path::Path) -> PathBuf {
    args.flags
        .get("scenarios")
        .cloned()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("eval/scenarios"))
}

pub async fn execute(args: Args) -> Result<ExitCode> {
    let root = find_repo_root()?;
    match args.command.as_str() {
        "run" => cmd_run(&args, &root).await,
        "verify-repeatability" => cmd_verify_repeatability(&args, &root).await,
        "compare" => cmd_compare(&args, &root).await,
        "report" => cmd_report(&args),
        "brain-watch" => cmd_brain_watch(&args, &root).await,
        "brain-sweep" => cmd_brain_sweep(&args, &root).await,
        "export-dialogue" => cmd_export_dialogue(&args),
        other => {
            bail!(
                "unknown command '{other}' (expected run|verify-repeatability|compare|report|brain-watch|brain-sweep|export-dialogue)"
            )
        }
    }
}

async fn cmd_run(args: &Args, root: &std::path::Path) -> Result<ExitCode> {
    let profile = args
        .flags
        .get("profile")
        .cloned()
        .unwrap_or_else(|| "wopr-linux-ci".to_string());
    let corpus = open_corpus(args, root).await?;
    println!("==> Running all eval scenarios…");
    let report = runner::run_all(root, &corpus, &scenarios_dir(args, root), &profile).await?;
    println!("==> Four-pillar scorecard:");
    print_scorecard(&report.metrics);
    if let Some(out) = args.flags.get("out") {
        write_json(&PathBuf::from(out), &report)?;
        println!("==> Report written to {out}");
    }
    Ok(ExitCode::SUCCESS)
}

async fn cmd_verify_repeatability(args: &Args, root: &std::path::Path) -> Result<ExitCode> {
    let profile = args
        .flags
        .get("profile")
        .cloned()
        .unwrap_or_else(|| "wopr-linux-ci".to_string());
    let corpus = open_corpus(args, root).await?;
    let sdir = scenarios_dir(args, root);

    println!("==> Repeatability run 1…");
    let run1 = runner::run_all(root, &corpus, &sdir, &profile).await?;
    println!("==> Repeatability run 2…");
    let run2 = runner::run_all(root, &corpus, &sdir, &profile).await?;

    println!("==> Deterministic metric comparison (tolerance 0.1%):");
    let a = run1.metrics.deterministic_pairs();
    let b: BTreeMap<&str, f64> = run2.metrics.deterministic_pairs().into_iter().collect();
    let mut failures = 0usize;
    for (name, va) in &a {
        let Some(vb) = b.get(name) else {
            println!("    [MISS] {name} missing in run 2");
            failures += 1;
            continue;
        };
        let tolerance = 0.001_f64.max(0.001 * va.abs());
        let delta = (va - vb).abs();
        let status = if delta <= tolerance { "ok" } else { "DRIFT" };
        println!("    [{status}] {name}: {va} vs {vb} (delta {delta:.6})");
        if delta > tolerance {
            failures += 1;
        }
    }
    if failures > 0 {
        bail!(
            "REQ-EVL-03 FAILED: {failures} deterministic metric(s) drifted beyond 0.1% \
             across back-to-back runs; baseline NOT written"
        );
    }
    println!("    All deterministic metrics identical within tolerance.");

    let out = args
        .flags
        .get("out")
        .cloned()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("eval/baselines/v1_0_mvp_baseline.json"));
    write_json(&out, &run1)?;
    println!(
        "==> [PASS] Repeatability verified; baseline locked at {}",
        out.display()
    );
    print_scorecard(&run1.metrics);
    Ok(ExitCode::SUCCESS)
}

async fn cmd_compare(args: &Args, root: &std::path::Path) -> Result<ExitCode> {
    let baseline_path = args
        .flags
        .get("baseline")
        .cloned()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("eval/baselines/v1_0_mvp_baseline.json"));
    let baseline_raw = std::fs::read_to_string(&baseline_path)
        .with_context(|| format!("reading baseline {}", baseline_path.display()))?;
    let baseline: EvalReport = serde_json::from_str(&baseline_raw)
        .with_context(|| format!("parsing baseline {}", baseline_path.display()))?;

    let current = if let Some(cur_path) = args.flags.get("current") {
        let raw = std::fs::read_to_string(cur_path)
            .with_context(|| format!("reading current report {cur_path}"))?;
        serde_json::from_str(&raw).with_context(|| format!("parsing {cur_path}"))?
    } else {
        let profile = args
            .flags
            .get("profile")
            .cloned()
            .unwrap_or_else(|| "wopr-linux-ci".to_string());
        let corpus = open_corpus(args, root).await?;
        println!("==> Running fresh eval for comparison…");
        runner::run_all(root, &corpus, &scenarios_dir(args, root), &profile).await?
    };

    let mut failures: Vec<String> = Vec::new();
    let bm = &baseline.metrics;
    let cm = &current.metrics;

    println!("==> Regression comparison vs {}:", baseline_path.display());

    // Default no-regression gates on deterministic metrics (lower-is-better).
    for name in [
        "noise_stt_leak_rate",
        "clean_speech_wer",
        "noisy_10db_wer",
        "noise_hallucination_fph",
        "streaming_normalized_erasure",
        "unmuted_false_interrupt_rate",
        "guard_benign_false_positive_rate",
    ] {
        let (Some(b), Some(c)) = (metric_by_name(bm, name), metric_by_name(cm, name)) else {
            continue;
        };
        // WER metrics carry the SPEC-12 +0.5% tolerance; others 0.1%.
        let tol = if name.contains("wer") { 0.005 } else { 0.001 };
        let ok = c <= b + tol;
        println!(
            "    [{}] {} (baseline {b}, current {c})",
            if ok { "ok" } else { "REGRESSION" },
            name
        );
        if !ok {
            failures.push(format!("{name}: {c} > baseline {b}"));
        }
    }
    // Default no-regression gates (higher-is-better).
    for name in [
        "onset_first_word_recall",
        "direct_address_f1",
        "bleed_rejection_rate",
        "context_topic_entity_recall",
        "skill_routing_accuracy",
        "guard_redaction_recall",
    ] {
        let (Some(b), Some(c)) = (metric_by_name(bm, name), metric_by_name(cm, name)) else {
            continue;
        };
        let ok = c >= b - 0.001;
        println!(
            "    [{}] {} (baseline {b}, current {c})",
            if ok { "ok" } else { "REGRESSION" },
            name
        );
        if !ok {
            failures.push(format!("{name}: {c} < baseline {b}"));
        }
    }
    // Hard v1.1 acceptance gates (`SPEC-12` §3) — opt-in via
    // `--enforce-v11-gates` so intermediate v1.1 development PRs only need
    // no-regression vs baseline; the release CI and the owning W-track pass
    // the flag to prove the v1.1 thresholds are met.
    if args.flags.contains_key("enforce-v11-gates") {
        if let Some(v) = cm.unmuted_false_interrupt_rate {
            if v > 0.0 {
                failures.push(format!(
                    "unmuted_false_interrupt_rate: v1.1 hard gate 0.0, got {v}"
                ));
            }
        }
        if let Some(v) = cm.guard_redaction_recall {
            if v < 1.0 {
                failures.push(format!(
                    "guard_redaction_recall: v1.1 hard gate 100%, got {v}"
                ));
            }
        }
        if let Some(v) = cm.guard_benign_false_positive_rate {
            if v > 0.0 {
                failures.push(format!(
                    "guard_benign_false_positive_rate: v1.1 hard gate 0%, got {v}"
                ));
            }
        }
        if let Some(v) = cm.noise_hallucination_fph {
            if v > 0.0 {
                failures.push(format!(
                    "noise_hallucination_fph: v1.1 hard gate 0.0, got {v}"
                ));
            }
        }
        if let Some(v) = cm.bleed_rejection_rate {
            if v < 0.95 {
                failures.push(format!(
                    "bleed_rejection_rate: v1.1 hard gate >= 0.95, got {v}"
                ));
            }
        }
        if let Some(v) = cm.skill_routing_accuracy {
            if v < 1.0 {
                failures.push(format!(
                    "skill_routing_accuracy: v1.1 hard gate 100%, got {v}"
                ));
            }
        }
    }

    // Explicit absolute threshold flags (REQ-EVL-04).
    if let Some(pct) = flag_f64(args, "require-silence-cpu-drop-pct")? {
        match (bm.silence_cpu_us_per_sec, cm.silence_cpu_us_per_sec) {
            (Some(b), Some(c)) => {
                let target = b * (1.0 - pct / 100.0);
                let ok = c <= target;
                println!(
                    "    [{}] silence_cpu_us_per_sec drop {pct}% (baseline {b}, current {c}, target ≤ {target})",
                    if ok { "ok" } else { "FAIL" }
                );
                if !ok {
                    failures.push(format!(
                        "silence_cpu_us_per_sec {c} exceeds target {target} ({pct}% drop)"
                    ));
                }
            }
            _ => failures.push("silence_cpu_us_per_sec missing for cpu-drop gate".into()),
        }
    }
    if let Some(min) = flag_f64(args, "require-onset-recall")? {
        let v = cm.onset_first_word_recall.unwrap_or(0.0);
        println!(
            "    [{}] onset_first_word_recall ≥ {min} (current {v})",
            if v >= min { "ok" } else { "FAIL" }
        );
        if v < min {
            failures.push(format!("onset_first_word_recall {v} < required {min}"));
        }
    }
    if let Some(max) = flag_f64(args, "max-noise-stt-leak")? {
        let v = cm.noise_stt_leak_rate.unwrap_or(1.0);
        println!(
            "    [{}] noise_stt_leak_rate ≤ {max} (current {v})",
            if v <= max { "ok" } else { "FAIL" }
        );
        if v > max {
            failures.push(format!("noise_stt_leak_rate {v} > allowed {max}"));
        }
    }
    if let Some(max) = flag_f64(args, "max-erasure-ratio")? {
        let v = cm.streaming_normalized_erasure.unwrap_or(1.0);
        println!(
            "    [{}] streaming_normalized_erasure ≤ {max} (current {v})",
            if v <= max { "ok" } else { "FAIL" }
        );
        if v > max {
            failures.push(format!("streaming_normalized_erasure {v} > allowed {max}"));
        }
    }

    if failures.is_empty() {
        println!("==> [PASS] No regressions vs baseline.");
        Ok(ExitCode::SUCCESS)
    } else {
        for f in &failures {
            eprintln!("mimir-eval compare: FAIL {f}");
        }
        bail!(
            "REQ-EVL-04 FAILED: {} regression gate(s) violated",
            failures.len()
        )
    }
}

fn cmd_report(args: &Args) -> Result<ExitCode> {
    let baseline_path = args
        .flags
        .get("baseline")
        .cloned()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("eval/baselines/v1_0_mvp_baseline.json"));
    let raw = std::fs::read_to_string(&baseline_path)
        .with_context(|| format!("reading baseline {}", baseline_path.display()))?;
    let report: EvalReport = serde_json::from_str(&raw)?;
    let md = render_markdown(&report);
    let out = args
        .flags
        .get("out")
        .cloned()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("eval/reports/v1_0_baseline.md"));
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out, md).with_context(|| format!("writing {}", out.display()))?;
    println!("==> Markdown report written to {}", out.display());
    Ok(ExitCode::SUCCESS)
}

fn metric_by_name(m: &Metrics, name: &str) -> Option<f64> {
    match name {
        "silence_cpu_us_per_sec" => m.silence_cpu_us_per_sec,
        "noise_stt_leak_rate" => m.noise_stt_leak_rate,
        "idle_timer_wakeups_per_min" => m.idle_timer_wakeups_per_min,
        "daemon_idle_rss_mb" => m.daemon_idle_rss_mb,
        "clean_speech_wer" => m.clean_speech_wer,
        "noisy_10db_wer" => m.noisy_10db_wer,
        "onset_first_word_recall" => m.onset_first_word_recall,
        "noise_hallucination_fph" => m.noise_hallucination_fph,
        "streaming_normalized_erasure" => m.streaming_normalized_erasure,
        "direct_address_f1" => m.direct_address_f1,
        "unmuted_false_interrupt_rate" => m.unmuted_false_interrupt_rate,
        "bleed_rejection_rate" => m.bleed_rejection_rate,
        "context_topic_entity_recall" => m.context_topic_entity_recall,
        "skill_routing_accuracy" => m.skill_routing_accuracy,
        "guard_redaction_recall" => m.guard_redaction_recall,
        "guard_benign_false_positive_rate" => m.guard_benign_false_positive_rate,
        _ => None,
    }
}

fn tuning_from_flags(args: &Args) -> mimir_core::RuntimeBrainTuning {
    let mut t = mimir_core::RuntimeBrainTuning::default();
    if let Some(v) = args.flags.get("hot-utts").and_then(|s| s.parse().ok()) {
        t.hot_window_max_utterances = v;
    }
    if let Some(v) = args.flags.get("hot-age").and_then(|s| s.parse().ok()) {
        t.hot_window_max_age_secs = v;
    }
    if let Some(v) = args.flags.get("episodes").and_then(|s| s.parse().ok()) {
        t.recent_episode_summaries_max = v;
    }
    if let Some(v) = args.flags.get("quiet-ms").and_then(|s| s.parse().ok()) {
        t.batch_quiet_window_ms = v;
    }
    if let Some(v) = args.flags.get("word-thr").and_then(|s| s.parse().ok()) {
        t.batch_word_threshold = v;
    }
    if let Some(v) = args.flags.get("dwell-secs").and_then(|s| s.parse().ok()) {
        t.long_term_theme_min_dwell_secs = v;
    }
    if let Some(v) = args.flags.get("confirmations").and_then(|s| s.parse().ok()) {
        t.long_term_theme_confirmations = v;
    }
    if let Some(v) = args.flags.get("drift-pct").and_then(|s| s.parse().ok()) {
        t.embedding_drift_threshold_pct = v;
    }
    t.sanitized()
}

async fn cmd_brain_watch(args: &Args, root: &std::path::Path) -> Result<ExitCode> {
    let dialogue_path = args
        .flags
        .get("dialogue")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("eval/dialogues/01_tangent_immunity.toml"));
    let fixture = load_dialogue_fixture(&dialogue_path)?;
    let strategy = args
        .flags
        .get("strategy")
        .map(String::as_str)
        .unwrap_or("S3-hybrid");
    let model = args.flags.get("model").map(String::as_str);
    let embed = args.flags.get("embed").map(String::as_str);
    let tuning = tuning_from_flags(args);
    let spec = BrainStrategySpec::from_name(strategy, model, embed, tuning)?;
    let result = run_dialogue_eval(&fixture, &spec, true).await?;

    if let Some(out) = args.flags.get("out") {
        let p = PathBuf::from(out);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&p, serde_json::to_string_pretty(&result)?)?;
        println!("==> Trace JSON written to {}", p.display());
    }
    if let Some(html_out) = args.flags.get("html") {
        let p = PathBuf::from(html_out);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&p, render_html_report(&[result]))?;
        println!("==> Interactive HTML trace written to {}", p.display());
    }
    Ok(ExitCode::SUCCESS)
}

async fn cmd_brain_sweep(args: &Args, root: &std::path::Path) -> Result<ExitCode> {
    let fixtures = if let Some(single) = args.flags.get("dialogue") {
        vec![load_dialogue_fixture(&PathBuf::from(single))?]
    } else {
        let dir = args
            .flags
            .get("dialogues")
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("eval/dialogues"));
        load_all_dialogue_fixtures(&dir)?
    };
    let strategies_csv = args
        .flags
        .get("strategies")
        .cloned()
        .unwrap_or_else(|| "S0-heuristic,S2-ollama,S3-hybrid".to_string());
    let model = args.flags.get("model").map(String::as_str);
    let embed = args.flags.get("embed").map(String::as_str);
    let base_tuning = tuning_from_flags(args);
    let print_live = args.flags.contains_key("verbose");

    let mut all_results: Vec<BrainRunResult> = Vec::new();
    println!(
        "==> Running brain-sweep across {} dialogue(s) × [{}]",
        fixtures.len(),
        strategies_csv
    );
    for strat_name in strategies_csv.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let spec = BrainStrategySpec::from_name(strat_name, model, embed, base_tuning.clone())?;
        for fixture in &fixtures {
            let res = run_dialogue_eval(fixture, &spec, print_live).await?;
            let s = &res.scorecard;
            println!(
                "  {:<30} | {:<36} | score={:5.1} | theme={:3.0}% | tang={:3.0}% | WD={:.3} | lat={:4}ms | copy={:.2} | calls={}(fb:{})",
                s.dialogue_id,
                s.strategy,
                s.composite_score,
                s.theme_accuracy_rate * 100.0,
                s.tangent_immunity_rate * 100.0,
                s.theme_window_diff,
                s.p50_latency_ms,
                s.mean_verbatim_copy_ratio,
                s.llm_calls,
                s.fallback_calls
            );
            all_results.push(res);
        }
    }

    if let Some(out) = args.flags.get("out") {
        let p = PathBuf::from(out);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&p, serde_json::to_string_pretty(&all_results)?)?;
        println!("==> Sweep JSON written to {}", p.display());
    }
    let html_path = args
        .flags
        .get("html")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("eval/reports/brain_sweep_report.html"));
    if let Some(parent) = html_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&html_path, render_html_report(&all_results))?;
    println!("==> Interactive HTML sweep report written to {}", html_path.display());
    Ok(ExitCode::SUCCESS)
}

fn cmd_export_dialogue(args: &Args) -> Result<ExitCode> {
    let db = args
        .flags
        .get("db")
        .map(PathBuf::from)
        .unwrap_or_else(|| mimir_core::MimirConfig::default_data_dir().join("mimir.db"));
    let limit = args
        .flags
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(40);
    let out = args
        .flags
        .get("out")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("eval/dialogues/exported_session.toml"));
    let count = export_dialogue_from_db(&db, limit, &out)?;
    println!(
        "==> Exported {count} SpeechGuard-sanitized utterances from {} to {}",
        db.display(),
        out.display()
    );
    Ok(ExitCode::SUCCESS)
}
