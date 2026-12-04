# Mimir — Agentic Engineering Guide (`AGENTS.md`)

Welcome! This repository is built and verified across **macOS Apple Silicon** (native menu bar app) and **WOPR OpenShell `build-heavy` Linux sandboxes** (`opencode-agent-rust` on CentOS Stream 10).

## 1. Non-Negotiable Architecture & Security Invariants

1. **Specification Synchronization (`SPEC-00`–`SPEC-11`)**
   - [`specs/manifest.yaml`](specs/manifest.yaml) and `specs/00-*.md` through `specs/11-*.md` are the source of truth.
   - Whenever you change behavior, traits, configuration defaults, or crate boundaries, update the corresponding spec document(s) in the **same commit/PR**.
2. **Post-STT Secret & Credential Redaction Chokepoint (`SPEC-11`, `REQ-GRD-01`)**
   - Raw unscreened STT strings (`RawSttOutput`) MUST NEVER escape `mimir-stt`.
   - Every downstream event, SQLite insert, LLM prompt, connector query, skill invocation, and UI row MUST accept only opaque `mimir_core::GuardedText` produced by `mimir-guard` (`< 100 µs` median budget).
   - Never construct `GuardedText::__new_from_speech_guard` outside `mimir-guard` (except inside `#[cfg(test)]` unit tests).
3. **Zero-Shell & Embedded Google Workspace Crate (`SPEC-05`, `SPEC-06`, `ADR-006`)**
   - **Never** invoke `sh -c`, `bash -c`, `zsh -c`, or spawn the `gws` CLI binary via `std::process::Command` / `tokio::process::Command`.
   - Google Workspace APIs MUST use the in-process `google-workspace` Rust library crate inside `mimir-connectors`.
   - Obsidian MUST use local SQLite FTS5 + `notify` / `obsidian://open` (never `obsidian-mcp`).
   - Structured CLI plugins (`CliStructuredConnector`) MUST execute fixed `argv` vectors with no shell interpolation.
4. **Unidirectional Crate Portability DAG (`SPEC-00` §4)**
   - `mimir-core` MUST NOT depend on any sibling `mimir-*` crate, `dioxus`, `tray-icon`, `muda`, `objc2`, `cpal`, or `google-workspace`.
   - Portable crates (`mimir-guard`, `mimir-audio`, `mimir-stt`, `mimir-context`, `mimir-brain`, `mimir-skills`, `mimir-connectors`, `mimir-actions`) MUST NOT depend on `objc2`, `cocoa`, `dioxus`, `tray-icon`, or `muda`.
   - Platform-specific code belongs in `mimir-platform` (`#[cfg(target_os = "macos")]` / `#[cfg(target_os = "linux")]`) or behind `mimir-ui`'s `desktop-shell` feature.

## 2. Standard Verification Command (`verify_cmd`)

Before finishing any task or opening a PR, run `./scripts/wopr-verify.sh` and ensure it exits `0`:

```bash
./scripts/wopr-verify.sh
```

Inside WOPR `build-heavy` sandboxes (`opencode-agent-rust`), `sccache` is pre-installed at `/opt/cargo/bin/sccache` (`scripts/wopr-verify.sh` enables `RUSTC_WRAPPER=sccache` automatically when available).

## 3. Git & PR Conventions for WOPR Agents

- Create descriptive topic branches (`feat/<slug>` or `fix/<slug>`), never push directly to `main`.
- Keep commits atomic (`feat(<crate>): ...`, `fix(<crate>): ...`, `docs(specs): ...`).
- Include `mimir-harness` output (`Gates 1–5 PASS`) in your PR summary.
