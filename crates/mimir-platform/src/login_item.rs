//! macOS LaunchAgent login-item management (`SPEC-07`, `REQ-UI-08`).
//!
//! Mimir starts at login via a plain `~/Library/LaunchAgents/io.mimir.app.plist`
//! written with `std::fs` — zero `launchctl` invocations, zero shell spawns
//! (`SPEC-00`, `SPEC-05`). `launchd` scans the per-user `LaunchAgents` directory at
//! login and starts Mimir with `--background` (`RunAtLoad = true`) so the Popover HUD
//! stays closed and the app sits quietly in the menu bar. `KeepAlive = false` is
//! deliberate: quitting Mimir from the tray menu actually stops it instead of
//! relaunching it forever.
//!
//! All file operations are portable `std::fs` calls so the unit tests below run
//! identically on Linux and macOS.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// `launchd` label of the Mimir login item.
pub const LAUNCH_AGENT_LABEL: &str = "io.mimir.app";
/// File name of the Mimir LaunchAgent plist inside `~/Library/LaunchAgents/`.
pub const LAUNCH_AGENT_PLIST_FILENAME: &str = "io.mimir.app.plist";

/// Absolute path of the Mimir LaunchAgent plist for a given home directory.
pub fn launch_agent_plist_path(home_dir: &Path) -> PathBuf {
    home_dir
        .join("Library")
        .join("LaunchAgents")
        .join(LAUNCH_AGENT_PLIST_FILENAME)
}

/// Renders the `launchd` plist for the Mimir login item: `ProgramArguments` launches
/// `binary_path` with `--background`, `RunAtLoad = true` starts Mimir at login, and
/// `KeepAlive = false` lets the user's Quit from the tray menu actually stop it
/// (`SPEC-07`, `REQ-UI-08`).
pub fn render_macos_launch_agent_plist(binary_path: &Path) -> String {
    let escaped_binary = xml_escape(&binary_path.to_string_lossy());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\
         \t<string>{LAUNCH_AGENT_LABEL}</string>\n\
         \t<key>ProgramArguments</key>\n\
         \t<array>\n\
         \t\t<string>{escaped_binary}</string>\n\
         \t\t<string>--background</string>\n\
         \t</array>\n\
         \t<key>RunAtLoad</key>\n\
         \t<true/>\n\
         \t<key>KeepAlive</key>\n\
         \t<false/>\n\
         </dict>\n\
         </plist>\n"
    )
}

/// Writes the Mimir LaunchAgent plist into the *real* user home
/// (`~/Library/LaunchAgents/io.mimir.app.plist`), creating the directory if needed.
pub fn install_macos_launch_agent(binary_path: &Path) -> Result<PathBuf> {
    let home_dir =
        dirs::home_dir().context("resolving home directory for LaunchAgent install")?;
    install_macos_launch_agent_in_home(&home_dir, binary_path)
}

/// Writes the Mimir LaunchAgent plist beneath an explicit home directory
/// (portable core used by [`install_macos_launch_agent`] and unit tests).
pub fn install_macos_launch_agent_in_home(
    home_dir: &Path,
    binary_path: &Path,
) -> Result<PathBuf> {
    let plist_path = launch_agent_plist_path(home_dir);
    if let Some(parent) = plist_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let plist = render_macos_launch_agent_plist(binary_path);
    std::fs::write(&plist_path, plist)
        .with_context(|| format!("writing {}", plist_path.display()))?;
    Ok(plist_path)
}

/// Removes the Mimir LaunchAgent plist from the *real* user home.
/// Returns `true` when a plist was removed, `false` when none was installed.
pub fn uninstall_macos_launch_agent() -> Result<bool> {
    let home_dir =
        dirs::home_dir().context("resolving home directory for LaunchAgent uninstall")?;
    uninstall_macos_launch_agent_in_home(&home_dir)
}

/// Removes the Mimir LaunchAgent plist beneath an explicit home directory.
pub fn uninstall_macos_launch_agent_in_home(home_dir: &Path) -> Result<bool> {
    let plist_path = launch_agent_plist_path(home_dir);
    if !plist_path.exists() {
        return Ok(false);
    }
    std::fs::remove_file(&plist_path)
        .with_context(|| format!("removing {}", plist_path.display()))?;
    Ok(true)
}

/// Escapes the five XML special characters for safe embedding inside plist
/// `<string>` values (shared by the client login item and the `v1.1` split
/// `mimird` daemon LaunchAgent renderers).
pub(crate) fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_renders_required_launch_agent_keys() {
        let plist =
            render_macos_launch_agent_plist(Path::new("/Applications/Mimir.app/Contents/MacOS/mimir"));
        assert!(plist.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(plist.contains("<key>Label</key>"));
        assert!(plist.contains("<string>io.mimir.app</string>"));
        assert!(plist.contains("<string>/Applications/Mimir.app/Contents/MacOS/mimir</string>"));
        assert!(plist.contains("<string>--background</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert!(plist.contains("<key>KeepAlive</key>\n\t<false/>"));
        assert!(plist.ends_with("</plist>\n"));
    }

    #[test]
    fn plist_escapes_xml_special_characters_in_binary_path() {
        let plist = render_macos_launch_agent_plist(Path::new("/Users/A & B/mimir<\"tao\">.app"));
        assert!(plist.contains("/Users/A &amp; B/mimir&lt;&quot;tao&quot;&gt;.app"));
        // No raw, unescaped specials from the path may leak into the XML.
        assert!(!plist.contains("A & B"));
        assert!(!plist.contains("mimir<"));
    }

    #[test]
    fn install_and_uninstall_launch_agent_roundtrip_in_temp_home() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let bin = home
            .join("Applications")
            .join("Mimir.app")
            .join("Contents")
            .join("MacOS")
            .join("mimir");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, b"#!/bin/true\n").unwrap();

        // Uninstall before install: nothing to remove.
        assert!(!uninstall_macos_launch_agent_in_home(home).unwrap());

        let plist = install_macos_launch_agent_in_home(home, &bin).unwrap();
        assert_eq!(
            plist,
            home.join("Library")
                .join("LaunchAgents")
                .join("io.mimir.app.plist")
        );
        let written = std::fs::read_to_string(&plist).unwrap();
        assert!(written.contains(&format!("<string>{}</string>", bin.to_str().unwrap())));
        assert!(written.contains("<string>--background</string>"));
        assert!(written.contains("<key>RunAtLoad</key>"));
        assert!(written.contains("<true/>"));
        assert!(written.contains("<key>KeepAlive</key>"));
        assert!(written.contains("<false/>"));

        // Reinstall is idempotent and overwrites cleanly.
        install_macos_launch_agent_in_home(home, &bin).unwrap();
        assert_eq!(
            std::fs::read_to_string(&plist).unwrap(),
            render_macos_launch_agent_plist(&bin)
        );

        assert!(uninstall_macos_launch_agent_in_home(home).unwrap());
        assert!(!plist.exists());
        assert!(!uninstall_macos_launch_agent_in_home(home).unwrap());
    }

    #[test]
    fn install_creates_missing_launch_agents_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        assert!(!home.join("Library").join("LaunchAgents").exists());
        let bin = home.join("mimir");
        std::fs::write(&bin, b"mimir-binary").unwrap();
        let plist = install_macos_launch_agent_in_home(home, &bin).unwrap();
        assert!(plist.is_file());
    }
}
