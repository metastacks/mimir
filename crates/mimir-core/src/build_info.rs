//! Compile-time incremental build & version metadata formatted in the user's
//! local timezone at runtime (`SPEC-07`).

use chrono::{DateTime, Local, TimeZone, Utc};

/// Immutable version & build metadata compiled into every Mimir binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildInfo {
    /// SemVer version from workspace `Cargo.toml` (e.g. `"1.1.0"`).
    pub version: &'static str,
    /// Monotonically increasing build number (from local macOS bundle counter,
    /// CI `GITHUB_RUN_NUMBER`, or `git rev-list --count HEAD`).
    pub build_number: u64,
    /// Short git SHA (with `-dirty` suffix when built with local edits).
    pub git_sha: &'static str,
    /// UTC Unix timestamp (seconds) when the binary was compiled.
    pub build_timestamp_unix: i64,
}

const COMPILED_BUILD_INFO: BuildInfo = BuildInfo {
    version: env!("CARGO_PKG_VERSION"),
    build_number: parse_u64_const(env!("MIMIR_BUILD_NUMBER")),
    git_sha: env!("MIMIR_GIT_SHA"),
    build_timestamp_unix: parse_i64_const(env!("MIMIR_BUILD_TIMESTAMP_UNIX")),
};

const fn parse_u64_const(s: &str) -> u64 {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut acc = 0u64;
    while i < bytes.len() {
        let b = bytes[i];
        if b >= b'0' && b <= b'9' {
            acc = acc.saturating_mul(10).saturating_add((b - b'0') as u64);
        }
        i += 1;
    }
    acc
}

const fn parse_i64_const(s: &str) -> i64 {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut neg = false;
    if !bytes.is_empty() && bytes[0] == b'-' {
        neg = true;
        i = 1;
    }
    let mut acc = 0i64;
    while i < bytes.len() {
        let b = bytes[i];
        if b >= b'0' && b <= b'9' {
            acc = acc.saturating_mul(10).saturating_add((b - b'0') as i64);
        }
        i += 1;
    }
    if neg {
        -acc
    } else {
        acc
    }
}

/// Returns the compile-time build & version metadata for the running binary.
pub fn current_build_info() -> BuildInfo {
    COMPILED_BUILD_INFO
}

impl BuildInfo {
    /// SemVer + incremental build identifier, e.g. `"v1.1.0+76"`.
    pub fn version_tag(&self) -> String {
        format!("v{}+{}", self.version, self.build_number)
    }

    /// Formats the build timestamp in a given `chrono::TimeZone` as a compact
    /// localized date & time, e.g. `"Dec 9 8:35 PM"`.
    pub fn format_short_in_tz<Tz: TimeZone>(&self, tz: &Tz) -> String
    where
        Tz::Offset: std::fmt::Display,
    {
        match DateTime::<Utc>::from_timestamp(self.build_timestamp_unix, 0) {
            Some(utc) => utc.with_timezone(tz).format("%b %-d %-I:%M %p").to_string(),
            None => "unknown build time".to_string(),
        }
    }

    /// Formats the build timestamp in a given `chrono::TimeZone` with full date,
    /// time, and timezone offset/abbreviation, e.g. `"Dec 9, 2026 8:35 PM CST"`.
    pub fn format_full_in_tz<Tz: TimeZone>(&self, tz: &Tz) -> String
    where
        Tz::Offset: std::fmt::Display,
    {
        match DateTime::<Utc>::from_timestamp(self.build_timestamp_unix, 0) {
            Some(utc) => {
                let dt = utc.with_timezone(tz);
                let tz_abbr = dt.format("%Z").to_string();
                let tz_label = if tz_abbr.trim().is_empty() {
                    dt.format("%:z").to_string()
                } else {
                    tz_abbr
                };
                format!("{} {}", dt.format("%b %-d, %Y %-I:%M %p"), tz_label)
            }
            None => "unknown build time".to_string(),
        }
    }

    /// Formats the build timestamp in the user's current local timezone (short),
    /// e.g. `"Dec 9 8:35 PM"`.
    pub fn local_datetime_short(&self) -> String {
        self.format_short_in_tz(&Local)
    }

    /// Formats the build timestamp in the user's current local timezone (full),
    /// e.g. `"Dec 9, 2026 8:35 PM CST"`.
    pub fn local_datetime_full(&self) -> String {
        self.format_full_in_tz(&Local)
    }

    /// Compact label displayed directly in the macOS menu bar beside the icon,
    /// e.g. `"v1.1.0+76 · Dec 9 8:35 PM"`.
    pub fn menubar_label(&self) -> String {
        format!("{} · {}", self.version_tag(), self.local_datetime_short())
    }

    /// Label displayed in the HUD header, e.g. `"v1.1.0+76 · Dec 9, 2026 8:35 PM"`.
    pub fn hud_label(&self) -> String {
        match DateTime::<Utc>::from_timestamp(self.build_timestamp_unix, 0) {
            Some(utc) => format!(
                "{} · {}",
                self.version_tag(),
                utc.with_timezone(&Local).format("%b %-d, %Y %-I:%M %p")
            ),
            None => self.version_tag(),
        }
    }

    /// Detailed label for the menu bar dropdown header, hover tooltip, and CLI,
    /// e.g. `"Mimir v1.1.0 (build 76 · 9e09891) · Dec 9, 2026 8:35 PM CST"`.
    pub fn full_label(&self) -> String {
        format!(
            "Mimir v{} (build {} · {}) · {}",
            self.version,
            self.build_number,
            self.git_sha,
            self.local_datetime_full()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    #[test]
    fn formats_localized_build_labels_and_incremental_version_cleanly() {
        // 2026-12-10T02:35:00Z -> 2026-12-09 8:35 PM in UTC-6 (CST).
        let sample = BuildInfo {
            version: "1.1.0",
            build_number: 76,
            git_sha: "9e09891",
            build_timestamp_unix: 1_796_870_100,
        };
        let cst = FixedOffset::west_opt(6 * 3600).expect("valid CST offset");
        assert_eq!(sample.version_tag(), "v1.1.0+76");
        assert_eq!(sample.format_short_in_tz(&cst), "Dec 9 8:35 PM");
        assert_eq!(sample.format_full_in_tz(&cst), "Dec 9, 2026 8:35 PM -06:00");
    }

    #[test]
    fn current_build_info_populates_version_and_timestamp() {
        let info = current_build_info();
        assert!(!info.version.is_empty());
        assert!(!info.git_sha.is_empty());
        assert!(info.build_timestamp_unix > 1_700_000_000);
        assert!(info.menubar_label().starts_with(&info.version_tag()));
        assert!(info.hud_label().starts_with(&info.version_tag()));
        assert!(info.full_label().contains(info.git_sha));
    }
}
