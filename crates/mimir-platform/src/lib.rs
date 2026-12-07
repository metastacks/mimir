//! `mimir-platform`: Thin OS adapters for macOS (`LSUIElement` Accessory activation
//! policy, browser/file opener, zero-polling `127.0.0.1` Google Meet Companion
//! Extension receiver, system sleep/wake + input-device hot-plug monitoring,
//! LaunchAgent login-item management, the `v1.1` interrupt-driven zero-polling
//! [`PlatformEventStream`], and the split `mimird` daemon lifecycle helpers),
//! with portable implementations and stubs for Linux & Android (`SPEC-00`,
//! `SPEC-03`, `SPEC-07`, `REQ-PLT-01`–`REQ-PLT-02`).

mod daemon;
mod login_item;
mod platform_events;
mod system_monitor;

pub use daemon::{
    apply_daemon_efficiency_core_qos, hud_client_argv, spawn_detached_hud_client,
    DaemonLaunchAgentOptions, DetachedHudClient, LaunchAgentManager, DAEMON_LAUNCH_AGENT_LABEL,
    DAEMON_LAUNCH_AGENT_PLIST_FILENAME, HUD_CLIENT_OPEN_FLAG,
};
pub use login_item::{
    install_macos_launch_agent, install_macos_launch_agent_in_home, launch_agent_plist_path,
    render_macos_launch_agent_plist, uninstall_macos_launch_agent,
    uninstall_macos_launch_agent_in_home, LAUNCH_AGENT_LABEL, LAUNCH_AGENT_PLIST_FILENAME,
};
pub use platform_events::{
    PlatformEventHandle, PlatformEventStream, PLATFORM_EVENT_CHANNEL_CAPACITY,
    PLATFORM_EVENT_POLLING_INTERVAL,
};
pub use system_monitor::{
    diff_input_device_uids, DeviceTopologyChange, PowerLifecycleEvent, SystemMonitorEvent,
    SystemPowerAndDeviceMonitor, SLEEP_WAKE_GAP_THRESHOLD_MS,
};

use anyhow::{Context, Result};
use async_trait::async_trait;
use mimir_core::{
    ActionExecutor, ActionOutcome, ActionRequest, ContextProbe, MeetingPlatform, MuteState,
    PartialContextSignal, SignalConfidence,
};
use serde::Deserialize;
use std::sync::{Arc, RwLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Desktop OS action executor (`NSWorkspace` / `open` on macOS, `xdg-open` on Linux).
#[derive(Default)]
pub struct DesktopActionExecutor;

#[async_trait]
impl ActionExecutor for DesktopActionExecutor {
    async fn execute(&self, req: &ActionRequest) -> Result<ActionOutcome> {
        match req {
            ActionRequest::OpenUrl { url, label, .. } => {
                open::that_detached(url)
                    .with_context(|| format!("opening URL {url} in default handler"))?;
                Ok(ActionOutcome::Executed {
                    detail: format!("Opened {label} ({url})"),
                })
            }
            ActionRequest::OpenFile {
                path,
                prefer_obsidian,
                ..
            } => {
                if *prefer_obsidian {
                    if let Some(uri) = try_derive_obsidian_uri(path) {
                        open::that_detached(&uri)?;
                        return Ok(ActionOutcome::Executed {
                            detail: format!("Opened in Obsidian ({uri})"),
                        });
                    }
                }
                open::that_detached(path)
                    .with_context(|| format!("opening file {}", path.display()))?;
                Ok(ActionOutcome::Executed {
                    detail: format!("Opened {}", path.display()),
                })
            }
            ActionRequest::AskUser(prompt) => Ok(ActionOutcome::AwaitingUserPrompt {
                prompt_id: prompt.prompt_id.clone(),
            }),
        }
    }
}

fn try_derive_obsidian_uri(path: &std::path::Path) -> Option<String> {
    // Walk ancestors looking for `.obsidian` vault marker directory.
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir.join(".obsidian").is_dir() {
            let vault_name = dir.file_name()?.to_str()?;
            let rel = path.strip_prefix(dir).ok()?.to_str()?;
            let rel_no_ext = rel.strip_suffix(".md").unwrap_or(rel);
            let encoded_vault = pct_encode(vault_name);
            let encoded_file = pct_encode(rel_no_ext);
            return Some(format!(
                "obsidian://open?vault={encoded_vault}&file={encoded_file}"
            ));
        }
        cur = dir.parent();
    }
    None
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct MeetExtensionPayload {
    pub in_call: bool,
    pub muted: Option<bool>,
    pub title: Option<String>,
    pub url: Option<String>,
}

/// Zero-polling context probe receiving push transitions from the Chromium Google Meet
/// Companion Extension over `http://127.0.0.1:<port>/meet-state` (`SPEC-03` §3).
#[derive(Clone, Default)]
pub struct GoogleMeetCompanionProbe {
    latest: Arc<RwLock<Option<(i64, MeetExtensionPayload)>>>,
}

impl GoogleMeetCompanionProbe {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&self, payload: MeetExtensionPayload, now_ms: i64) {
        *self.latest.write().expect("meet lock") = Some((now_ms, payload));
    }

    pub async fn serve_localhost(self, port: u16) -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", port)).await?;
        tracing::info!("Google Meet companion probe listening on 127.0.0.1:{port}");
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                continue;
            };
            let probe = self.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("OPTIONS ") {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: https://meet.google.com\r\nAccess-Control-Allow-Headers: content-type\r\nAccess-Control-Allow-Methods: POST, OPTIONS\r\n\r\n",
                        )
                        .await;
                    return;
                }
                if let Some(body_idx) = req.find("\r\n\r\n") {
                    let body = &req[(body_idx + 4)..];
                    if let Ok(payload) = serde_json::from_str::<MeetExtensionPayload>(body) {
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as i64)
                            .unwrap_or(0);
                        probe.update(payload, now_ms);
                    }
                }
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: https://meet.google.com\r\nContent-Length: 2\r\n\r\nok",
                    )
                    .await;
            });
        }
    }
}

#[async_trait]
impl ContextProbe for GoogleMeetCompanionProbe {
    fn id(&self) -> &str {
        "meet-extension"
    }

    async fn poll_context(&self, now_ms: i64) -> Result<PartialContextSignal> {
        let guard = self.latest.read().expect("meet lock");
        let Some((ts, payload)) = guard.as_ref() else {
            return Ok(PartialContextSignal {
                source_id: "meet-extension".to_string(),
                ..Default::default()
            });
        };
        // Expire stale extension state if browser closed without sending teardown (> 90s).
        if now_ms - *ts > 90_000 {
            return Ok(PartialContextSignal {
                source_id: "meet-extension".to_string(),
                in_call: Some(false),
                ..Default::default()
            });
        }
        let mute_state = match payload.muted {
            Some(true) => MuteState::Muted,
            Some(false) => MuteState::Unmuted,
            None => MuteState::Unknown,
        };
        Ok(PartialContextSignal {
            source_id: "meet-extension".to_string(),
            in_call: Some(payload.in_call),
            platform: Some(MeetingPlatform::GoogleMeet),
            mute_state: Some(mute_state),
            mute_confidence: Some(if payload.muted.is_some() {
                SignalConfidence::High
            } else {
                SignalConfidence::Low
            }),
            meeting_title: payload.title.clone(),
            meeting_url: payload.url.clone(),
            ..Default::default()
        })
    }
}

/// Configures macOS `NSApplicationActivationPolicy::Accessory` (`LSUIElement` behavior)
/// so Mimir runs exclusively in the top-right menu bar with no Dock icon (`REQ-UI-01`, `AC-023`).
pub fn configure_macos_accessory_app() {
    #[cfg(target_os = "macos")]
    {
        use objc2::msg_send;
        use objc2::runtime::{AnyClass, AnyObject};
        unsafe {
            if let Some(ns_app_cls) = AnyClass::get(c"NSApplication") {
                let app: *mut AnyObject = msg_send![ns_app_cls, sharedApplication];
                if !app.is_null() {
                    // NSApplicationActivationPolicyAccessory = 1
                    let _: bool = msg_send![app, setActivationPolicy: 1isize];
                }
            }
        }
    }
}

/// Activates the macOS accessory app so the Popover HUD comes to the foreground and
/// accepts keyboard shortcuts (`⌘Q`) and first-click events immediately.
pub fn activate_macos_app() {
    #[cfg(target_os = "macos")]
    {
        use objc2::msg_send;
        use objc2::runtime::{AnyClass, AnyObject};
        unsafe {
            if let Some(ns_app_cls) = AnyClass::get(c"NSApplication") {
                let app: *mut AnyObject = msg_send![ns_app_cls, sharedApplication];
                if !app.is_null() {
                    let _: () = msg_send![app, activateIgnoringOtherApps: true];
                }
            }
        }
    }
}
