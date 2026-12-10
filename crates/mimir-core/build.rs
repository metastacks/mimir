use std::env;
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn run_git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    env::var(key).ok().and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn main() {
    println!("cargo:rerun-if-env-changed=MIMIR_BUILD_NUMBER");
    println!("cargo:rerun-if-env-changed=MIMIR_BUILD_TIMESTAMP_UTC");
    println!("cargo:rerun-if-env-changed=MIMIR_GIT_SHA");
    println!("cargo:rerun-if-env-changed=GITHUB_RUN_NUMBER");

    // Re-stamp metadata whenever HEAD advances to a new commit.
    let git_head = Path::new("../../.git/HEAD");
    if git_head.is_file() {
        println!("cargo:rerun-if-changed=../../.git/HEAD");
        if let Ok(head_contents) = std::fs::read_to_string(git_head) {
            if let Some(ref_path) = head_contents.trim().strip_prefix("ref: ") {
                let full_ref = Path::new("../../.git").join(ref_path);
                if full_ref.is_file() {
                    println!("cargo:rerun-if-changed={}", full_ref.display());
                }
            }
        }
    }

    // Incremental build number precedence:
    // 1. Explicit `MIMIR_BUILD_NUMBER` (from `macos/scripts/build-app.sh` local counter or release CI)
    // 2. GitHub Actions `GITHUB_RUN_NUMBER`
    // 3. Monotonic git commit count (`git rev-list --count HEAD`)
    // 4. Fallback `0`
    let build_number = non_empty_env("MIMIR_BUILD_NUMBER")
        .or_else(|| non_empty_env("GITHUB_RUN_NUMBER"))
        .or_else(|| run_git(&["rev-list", "--count", "HEAD"]))
        .and_then(|raw| raw.parse::<u64>().ok().map(|n| n.to_string()))
        .unwrap_or_else(|| "0".to_string());

    // Build UTC Unix timestamp (localized at runtime using the user's local timezone).
    let build_ts_unix = non_empty_env("MIMIR_BUILD_TIMESTAMP_UTC")
        .and_then(|raw| raw.parse::<i64>().ok().map(|ts| ts.to_string()))
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs().to_string())
                .unwrap_or_else(|_| "0".to_string())
        });

    // Short git revision (+ `-dirty` if local working tree has uncommitted edits).
    let git_sha = non_empty_env("MIMIR_GIT_SHA").unwrap_or_else(|| {
        let base = run_git(&["rev-parse", "--short=7", "HEAD"]).unwrap_or_else(|| "nogit".into());
        let dirty = run_git(&["status", "--porcelain"]).is_some();
        if dirty && base != "nogit" {
            format!("{base}-dirty")
        } else {
            base
        }
    });

    println!("cargo:rustc-env=MIMIR_BUILD_NUMBER={build_number}");
    println!("cargo:rustc-env=MIMIR_BUILD_TIMESTAMP_UNIX={build_ts_unix}");
    println!("cargo:rustc-env=MIMIR_GIT_SHA={git_sha}");
}
