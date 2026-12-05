#!/usr/bin/env bash
# Canonical verification gate for Mimir (local macOS, GitHub Actions CI, and WOPR OpenShell `wopr goal`).
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

if [[ -d "/opt/rustup" ]]; then
  export RUSTUP_HOME="${RUSTUP_HOME:-/opt/rustup}"
  export CARGO_HOME="${CARGO_HOME:-/sandbox/.cargo}"
  export PATH="/sandbox/.cargo/bin:/opt/cargo/bin:${PATH}"
fi

if command -v sccache &>/dev/null && [[ -z "${RUSTC_WRAPPER:-}" ]]; then
  export RUSTC_WRAPPER="sccache"
fi

# Inside WOPR OpenShell sandboxes (`/sandbox` is a 2 GiB iSCSI PVC while `/tmp` sits
# on gpu-0's 1.8 TiB local NVMe), place Cargo build artifacts on `/tmp/mimir-target`,
# match CARGO_BUILD_JOBS to the 4-CPU `build-heavy` profile, and opt into the
# cluster-internal WebDAV `sccache-cache` when reachable (falling back to local disk).
if [[ -d "/sandbox/workspace" ]]; then
  export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/mimir-target}"
  export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}"
  export CARGO_PROFILE_TEST_DEBUG="${CARGO_PROFILE_TEST_DEBUG:-0}"
  export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
  if [[ -z "${SCCACHE_WEBDAV_ENDPOINT:-}" ]] && command -v curl &>/dev/null; then
    if curl -fsS --max-time 2 -I "http://sccache-cache.openshell.svc.cluster.local:8080/" &>/dev/null; then
      export SCCACHE_WEBDAV_ENDPOINT="http://sccache-cache.openshell.svc.cluster.local:8080/"
    fi
  fi
fi

echo "==> [1/4] Checking default feature compilation & tests..."
cargo test --workspace

echo "==> [2/4] Running strict lints across workspace..."
if cargo clippy --version &>/dev/null; then
  cargo clippy --workspace --all-targets -- -D warnings
else
  echo "    (clippy component not installed; enforcing RUSTFLAGS='-D warnings' cargo check)"
  RUSTFLAGS="-D warnings" cargo check --workspace --all-targets
fi

echo "==> [3/4] Running Mimir 5-Gate Verification Harness (SPEC-00..SPEC-11, AC-001..AC-034)..."
cargo run -p mimir-harness

echo "==> [4/4] Verifying headless binary smoke check..."
cargo run -p mimir-app -- --headless-check

echo "ALL MIMIR VERIFICATION CHECKS PASSED."
