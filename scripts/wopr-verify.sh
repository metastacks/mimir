#!/usr/bin/env bash
# Canonical verification gate for Mimir (local macOS, GitHub Actions CI, and WOPR OpenShell `wopr goal`).
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

if command -v sccache &>/dev/null && [[ -z "${RUSTC_WRAPPER:-}" ]]; then
  export RUSTC_WRAPPER="sccache"
fi

echo "==> [1/4] Checkingheadless/default feature compilation & tests..."
cargo test --workspace

echo "==> [2/4] Running Clippy lints across workspace..."
cargo clippy --workspace --all-targets -- -D warnings

echo "==> [3/4] Running Mimir 5-Gate Verification Harness (SPEC-00..SPEC-11, AC-001..AC-034)..."
cargo run -p mimir-harness

echo "==> [4/4] Verifying headless binary smoke check..."
cargo run -p mimir-app -- --headless-check

echo "ALL MIMIR VERIFICATION CHECKS PASSED."
