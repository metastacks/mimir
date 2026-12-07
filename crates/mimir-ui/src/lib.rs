//! `mimir-ui`: Dioxus 0.7 menu bar icon state machine (`tray-icon`/`muda`),
//! top-right Popover HUD, live transcript & skill/context stream, interactive
//! `AskUser` prompt card, Mini-Mode, Screen-Share Safe Mode, and the pinned
//! bottom **ADHD Context Reel** (`SPEC-07`, `ADR-001`, `AC-023`–`AC-026`).

#[cfg(feature = "desktop-shell")]
use dioxus::desktop::tao::dpi::{LogicalPosition, LogicalSize};
#[cfg(feature = "desktop-shell")]
use dioxus::desktop::tao::event::{Event, WindowEvent};
#[cfg(feature = "desktop-shell")]
use dioxus::desktop::trayicon::menu::{Menu, MenuItem, PredefinedMenuItem};
#[cfg(feature = "desktop-shell")]
use dioxus::desktop::trayicon::{init_tray_icon, use_tray_icon, Icon};
#[cfg(feature = "desktop-shell")]
use dioxus::desktop::{
    use_global_shortcut, use_muda_event_handler, use_tray_menu_event_handler, use_window,
    use_wry_event_handler, Config, HotKeyState, WindowBuilder, WindowCloseBehaviour,
};
#[cfg(feature = "desktop-shell")]
use dioxus::prelude::*;
use mimir_core::{
    AdhdContextReel, AudioEvent, BrainEvent, ContextItem, ContextMode, EventBus, GuardEvent,
    MenuBarState, MimirEvent, RedactionKind, SituationalContext, SkillEvent, TranscriptEvent,
    UiCommand, UserPromptRequest, UtteranceId,
};
#[cfg(feature = "desktop-shell")]
use mimir_core::MuteState;
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamFilterTab {
    All,
    Transcript,
    Context,
    Skills,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptRow {
    pub utterance_id: UtteranceId,
    pub badge: String,
    pub text: String,
    pub is_partial: bool,
    pub redacted: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SkillPillRow {
    pub skill_id: String,
    pub summary: String,
}

/// Testable reactive UI model enforcing partial-to-final continuity (`AC-024`),
/// pinned ADHD Context Reel state, and visibility gating (`AC-026`).
#[derive(Clone, Debug)]
pub struct HudStateModel {
    pub visible: bool,
    pub pinned: bool,
    pub mini_mode: bool,
    pub privacy_paused: bool,
    pub screen_share_safe: bool,
    pub show_breadcrumbs: bool,
    pub active_tab: StreamFilterTab,
    pub menu_bar_state: MenuBarState,
    pub active_mic_name: String,
    pub rms_bars: [f32; 7],
    pub is_speech_active: bool,
    pub context: SituationalContext,
    pub utterances: VecDeque<TranscriptRow>,
    pub interpretations: VecDeque<String>,
    pub context_cards: VecDeque<ContextItem>,
    pub skill_pills: VecDeque<SkillPillRow>,
    pub assistant_replies: VecDeque<String>,
    pub shield_notices: VecDeque<String>,
    pub active_prompt: Option<UserPromptRequest>,
    pub adhd_reel: AdhdContextReel,
    pub breadcrumb_history: VecDeque<String>,
}

impl Default for HudStateModel {
    fn default() -> Self {
        Self {
            visible: false,
            pinned: false,
            mini_mode: false,
            privacy_paused: false,
            screen_share_safe: false,
            show_breadcrumbs: false,
            active_tab: StreamFilterTab::All,
            menu_bar_state: MenuBarState::IdleListening,
            active_mic_name: "Default Microphone".to_string(),
            rms_bars: [0.12; 7],
            is_speech_active: false,
            context: SituationalContext::default(),
            utterances: VecDeque::new(),
            interpretations: VecDeque::new(),
            context_cards: VecDeque::new(),
            skill_pills: VecDeque::new(),
            assistant_replies: VecDeque::new(),
            shield_notices: VecDeque::new(),
            active_prompt: None,
            adhd_reel: AdhdContextReel::default(),
            breadcrumb_history: VecDeque::new(),
        }
    }
}

impl HudStateModel {
    pub fn apply_event(&mut self, event: MimirEvent) {
        match event {
            MimirEvent::Audio(ae) => match ae {
                AudioEvent::DeviceAttached { display_name, .. } => {
                    self.active_mic_name = display_name;
                    self.recompute_menubar_state();
                }
                AudioEvent::DeviceFallback { active_uid, .. } => {
                    self.active_mic_name = format!("{active_uid} (Fallback)");
                    self.recompute_menubar_state();
                }
                AudioEvent::DeviceUnavailable { .. } => {
                    self.menu_bar_state = MenuBarState::MicError;
                }
                AudioEvent::CapturePaused { .. } => {
                    self.privacy_paused = true;
                    self.menu_bar_state = MenuBarState::PausedPrivacy;
                }
                AudioEvent::CaptureResumed { .. } => {
                    self.privacy_paused = false;
                    self.recompute_menubar_state();
                }
                AudioEvent::SpeechStarted { .. } => {
                    self.is_speech_active = true;
                    self.recompute_menubar_state();
                }
                AudioEvent::SpeechEnded { .. } => {
                    self.is_speech_active = false;
                    self.recompute_menubar_state();
                }
                AudioEvent::Telemetry {
                    rms_db, is_speech, ..
                } => {
                    // Ignore any stray telemetry if HUD is hidden (`AC-026`).
                    if !self.visible {
                        return;
                    }
                    self.is_speech_active = is_speech;
                    let norm = ((rms_db + 60.0) / 55.0).clamp(0.08, 1.0);
                    self.rms_bars.rotate_left(1);
                    self.rms_bars[6] = norm;
                }
                _ => {}
            },
            MimirEvent::Transcript(te) => match te {
                TranscriptEvent::Partial {
                    utterance_id, text, ..
                } => {
                    let badge = self.speaker_badge();
                    self.upsert_utterance(TranscriptRow {
                        utterance_id,
                        badge,
                        text: text.as_str().to_string(),
                        is_partial: true,
                        redacted: text.has_redactions(),
                    });
                }
                TranscriptEvent::Final {
                    utterance_id, text, ..
                } => {
                    let badge = self.speaker_badge();
                    self.upsert_utterance(TranscriptRow {
                        utterance_id,
                        badge,
                        text: text.as_str().to_string(),
                        is_partial: false,
                        redacted: text.has_redactions(),
                    });
                }
                TranscriptEvent::Discarded { utterance_id, .. } => {
                    self.utterances.retain(|u| u.utterance_id != utterance_id);
                }
            },
            MimirEvent::Guard(GuardEvent::SecretRedacted { kinds, .. }) => {
                let label = kinds
                    .first()
                    .copied()
                    .unwrap_or(RedactionKind::CustomRule)
                    .placeholder();
                self.shield_notices.push_back(format!(
                    "Redacted sensitive speech ({label}) — kept off cloud & disk."
                ));
                while self.shield_notices.len() > 4 {
                    self.shield_notices.pop_front();
                }
            }
            MimirEvent::ContextChanged(ctx) => {
                self.context = ctx;
                self.recompute_menubar_state();
            }
            MimirEvent::Brain(be) => match be {
                BrainEvent::InterpretationNote { summary, .. } => {
                    self.interpretations.push_back(summary);
                    while self.interpretations.len() > 20 {
                        self.interpretations.pop_front();
                    }
                }
                BrainEvent::AdhdReelUpdated(reel) => {
                    if !reel.where_we_came_from.is_empty()
                        && self.breadcrumb_history.back() != Some(&reel.where_we_came_from)
                    {
                        self.breadcrumb_history
                            .push_back(reel.where_we_came_from.clone());
                        while self.breadcrumb_history.len() > 5 {
                            self.breadcrumb_history.pop_front();
                        }
                    }
                    self.adhd_reel = reel;
                }
                BrainEvent::ContextItemsSurfaced { items, .. } => {
                    for item in items {
                        if !self.context_cards.iter().any(|c| c.id == item.id) {
                            self.context_cards.push_front(item);
                        }
                    }
                    while self.context_cards.len() > 12 {
                        self.context_cards.pop_back();
                    }
                }
                BrainEvent::AssistantResponseComplete { markdown, .. } => {
                    self.assistant_replies.push_back(markdown);
                    while self.assistant_replies.len() > 15 {
                        self.assistant_replies.pop_front();
                    }
                }
                BrainEvent::ClarificationRequested(prompt) => {
                    self.active_prompt = Some(prompt);
                    self.recompute_menubar_state();
                }
                _ => {}
            },
            MimirEvent::Skill(SkillEvent::SkillCompleted {
                skill_id, summary, ..
            }) => {
                self.skill_pills.push_back(SkillPillRow { skill_id, summary });
                while self.skill_pills.len() > 15 {
                    self.skill_pills.pop_front();
                }
            }
            MimirEvent::Ui(cmd) => match cmd {
                UiCommand::SetVisibility { open, mini_mode } => {
                    self.visible = open;
                    self.mini_mode = mini_mode;
                }
                UiCommand::SetPinned { pinned } => {
                    self.pinned = pinned;
                }
                UiCommand::SetPrivacyPause { paused } => {
                    self.privacy_paused = paused;
                    self.recompute_menubar_state();
                }
                UiCommand::SetScreenShareSafe { enabled } => {
                    self.screen_share_safe = enabled;
                }
                UiCommand::ResolveUserPrompt { .. } => {
                    self.active_prompt = None;
                    self.recompute_menubar_state();
                }
                _ => {}
            },
            _ => {}
        }
    }

    /// Replaces in-place when `UtteranceId` already exists as a streaming partial (`AC-024`).
    fn upsert_utterance(&mut self, row: TranscriptRow) {
        if let Some(existing) = self
            .utterances
            .iter_mut()
            .rev()
            .find(|u| u.utterance_id == row.utterance_id)
        {
            *existing = row;
            return;
        }
        self.utterances.push_back(row);
        while self.utterances.len() > 150 {
            self.utterances.pop_front();
        }
    }

    fn speaker_badge(&self) -> String {
        match self.context.mode {
            ContextMode::InMeetingMuted => "YOU (Muted)".to_string(),
            ContextMode::InMeetingUnmuted => "YOU (Meeting)".to_string(),
            _ => "YOU".to_string(),
        }
    }

    pub fn recompute_menubar_state(&mut self) {
        self.menu_bar_state = if self.privacy_paused {
            MenuBarState::PausedPrivacy
        } else if self.active_prompt.is_some() {
            MenuBarState::PromptWaiting
        } else if self.context.mode == ContextMode::InMeetingMuted {
            MenuBarState::InMeetingMuted
        } else if self.context.mode == ContextMode::InMeetingUnmuted {
            MenuBarState::InMeetingUnmuted
        } else if self.is_speech_active {
            MenuBarState::ActiveSpeech
        } else {
            MenuBarState::IdleListening
        };
    }
}

/// Renders crisp 32×32 RGBA pixel bytes (`4096` bytes) matching each `MenuBarState` (`SPEC-07` §4).
pub fn render_menubar_rgba_bytes(state: MenuBarState) -> Vec<u8> {
    let size = 32usize;
    let mut rgba = vec![0u8; size * size * 4];

    let base_alpha: u8 = if state == MenuBarState::PausedPrivacy {
        110
    } else {
        235
    };

    // Draw stylized Mimir rune / soundwave vertical bars in crisp white/template foreground.
    let bar_heights = [8usize, 16, 22, 14, 19];
    let bar_xs = [6usize, 11, 16, 21, 26];
    for (&bx, &bh) in bar_xs.iter().zip(bar_heights.iter()) {
        let y_top = (size - bh) / 2;
        for y in y_top..(y_top + bh) {
            for x in bx.saturating_sub(1)..=(bx + 1).min(size - 1) {
                let idx = (y * size + x) * 4;
                rgba[idx] = 245;
                rgba[idx + 1] = 247;
                rgba[idx + 2] = 250;
                rgba[idx + 3] = base_alpha;
            }
        }
    }

    // State accent dot in top-right corner (`InMeetingMuted` = warm amber/teal attention dot;
    // `PromptWaiting` = sky blue; `MicError` = coral red).
    let badge_rgb: Option<[u8; 3]> = match state {
        MenuBarState::InMeetingMuted => Some([245, 166, 35]),
        MenuBarState::PromptWaiting => Some([56, 189, 248]),
        MenuBarState::MicError => Some([239, 68, 68]),
        MenuBarState::ActiveSpeech => Some([52, 211, 153]),
        _ => None,
    };

    if let Some([r, g, b]) = badge_rgb {
        for y in 2..10 {
            for x in 22..30 {
                let dx = x as i32 - 26;
                let dy = y as i32 - 6;
                if dx * dx + dy * dy <= 14 {
                    let idx = (y * size + x) * 4;
                    rgba[idx] = r;
                    rgba[idx + 1] = g;
                    rgba[idx + 2] = b;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }

    rgba
}

/// Renders a crisp 32×32 RGBA tray icon matching each `MenuBarState` (`SPEC-07` §4).
#[cfg(feature = "desktop-shell")]
pub fn build_menubar_rgba_icon(state: MenuBarState) -> Icon {
    let rgba = render_menubar_rgba_bytes(state);
    Icon::from_rgba(rgba, 32, 32).expect("valid 32x32 RGBA tray icon")
}

/// Headless fallback when built without the `desktop-shell` GUI feature (e.g., Linux CI / WOPR sandboxes).
#[cfg(not(feature = "desktop-shell"))]
pub fn launch_menubar_hud(
    _bus: EventBus,
    _width: u32,
    _height: u32,
    _start_pinned: bool,
    _available_mics: Vec<String>,
) {
}

/// Places the Popover HUD cleanly in the top-right corner of the active monitor.
#[cfg(feature = "desktop-shell")]
fn position_hud_top_right(win: &dioxus::desktop::DesktopContext, full_width: u32) {
    if let Some(mon) = win
        .window
        .current_monitor()
        .or_else(|| win.window.primary_monitor())
    {
        let scale = mon.scale_factor().max(1.0);
        let mon_pos = mon.position();
        let mon_size = mon.size();
        let logical_x = (f64::from(mon_pos.x) / scale)
            + (f64::from(mon_size.width) / scale)
            - f64::from(full_width)
            - 16.0;
        let logical_y = (f64::from(mon_pos.y) / scale) + 36.0;
        win.window
            .set_outer_position(LogicalPosition::new(logical_x.max(16.0), logical_y));
    }
}

/// Brings the Popover HUD into view and activates the macOS accessory app for immediate clicks/keys.
#[cfg(feature = "desktop-shell")]
fn show_and_activate_hud(win: &dioxus::desktop::DesktopContext, full_width: u32) {
    position_hud_top_right(win, full_width);
    win.window.set_visible(true);
    mimir_platform::activate_macos_app();
    win.window.set_focus();
}

/// Immediately hides the HUD and tray icon, asks the background coordinator to drop Metal STT,
/// and guarantees process exit within 100 ms so Mimir cleanly leaves the menu bar / taskbar.
#[cfg(feature = "desktop-shell")]
fn trigger_clean_quit(
    win: &dioxus::desktop::DesktopContext,
    tray: &Option<dioxus::desktop::trayicon::TrayIcon>,
    bus: &EventBus,
) {
    win.window.set_visible(false);
    if let Some(t) = tray {
        let _ = t.set_visible(false);
    }
    bus.publish(MimirEvent::Ui(UiCommand::QuitApp));
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        std::process::exit(0);
    });
}

/// Launches the Dioxus 0.7 macOS Menu Bar + Top-Right Popover HUD (`SPEC-07`).
#[cfg(feature = "desktop-shell")]
pub fn launch_menubar_hud(
    bus: EventBus,
    width: u32,
    height: u32,
    start_pinned: bool,
    available_mics: Vec<String>,
) {
    let window_builder = WindowBuilder::new()
        .with_title("Mimir")
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top(true)
        .with_visible(start_pinned)
        .with_inner_size(LogicalSize::new(f64::from(width), f64::from(height)))
        .with_position(LogicalPosition::new(1020.0, 32.0));

    let cfg = Config::new()
        .with_window(window_builder)
        .with_close_behaviour(WindowCloseBehaviour::WindowCloses);

    if start_pinned {
        bus.set_ui_visible(true);
    }

    dioxus::LaunchBuilder::desktop()
        .with_cfg(cfg)
        .with_context((bus, width, height, start_pinned, available_mics))
        .launch(MimirHudApp);
}

#[cfg(feature = "desktop-shell")]
#[component]
fn MimirHudApp() -> Element {
    let (bus, full_width, full_height, start_pinned, available_mics) =
        use_context::<(EventBus, u32, u32, bool, Vec<String>)>();
    let win = use_window();

    let mut hud = use_signal(|| {
        let mut m = HudStateModel {
            visible: start_pinned,
            pinned: start_pinned,
            ..Default::default()
        };
        if let Some(first_mic) = available_mics.first() {
            m.active_mic_name = first_mic.clone();
        }
        m
    });
    let mut input_draft = use_signal(String::new);
    let mut show_test_bar = use_signal(|| false);
    let mut last_shown_at = use_signal(std::time::Instant::now);

    // Initialize native menu bar icon + native dropdown menu (`tray-icon` + `muda`),
    // keeping `Menu` and all `MenuItem`s alive for the entire app lifetime so macOS
    // `muda` `MenuChild` ivar pointers remain valid when items are clicked!
    let _menu_keepalive = use_hook({
        let initial_state = hud.read().menu_bar_state;
        let win_init = win.clone();
        move || {
            let menu = Menu::new();
            let toggle_item = MenuItem::with_id("toggle_hud", "Show / Hide Mimir HUD", true, None);
            let pause_item = MenuItem::with_id("toggle_pause", "Pause / Resume Mic", true, None);
            let mini_item = MenuItem::with_id("toggle_mini", "Toggle Mini ADHD Reel", true, None);
            let sep_item = PredefinedMenuItem::separator();
            let quit_item = MenuItem::with_id("quit_mimir", "Quit Mimir", true, None);
            let _ = menu.append_items(&[
                &toggle_item,
                &pause_item,
                &mini_item,
                &sep_item,
                &quit_item,
            ]);
            let tray = init_tray_icon(menu.clone(), Some(build_menubar_rgba_icon(initial_state)));
            // Dioxus defaults `with_menu_on_left_click(false)`; explicitly enable it on macOS
            // so left-clicking the menu bar icon always opens Show/Hide HUD & Quit Mimir.
            tray.set_show_menu_on_left_click(true);
            if start_pinned {
                show_and_activate_hud(&win_init, full_width);
            }
            (menu, toggle_item, pause_item, mini_item, sep_item, quit_item)
        }
    });

    let tray_handle = use_tray_icon();

    // Shared menu-item dispatcher wired to both tray-menu and muda event hooks on macOS.
    let dispatch_menu_id = {
        let bus = bus.clone();
        let win = win.clone();
        let tray_for_menu = tray_handle.clone();
        move |menu_id: &str| match menu_id {
            "toggle_hud" => {
                let next_open = !hud.read().visible;
                let is_mini = hud.read().mini_mode;
                hud.write().visible = next_open;
                if next_open {
                    last_shown_at.set(std::time::Instant::now());
                    show_and_activate_hud(&win, full_width);
                } else {
                    win.window.set_visible(false);
                }
                bus.publish(MimirEvent::Ui(UiCommand::SetVisibility {
                    open: next_open,
                    mini_mode: is_mini,
                }));
            }
            "toggle_pause" => {
                let next_paused = !hud.read().privacy_paused;
                hud.write().privacy_paused = next_paused;
                bus.publish(MimirEvent::Ui(UiCommand::SetPrivacyPause {
                    paused: next_paused,
                }));
            }
            "toggle_mini" => {
                let next_mini = !hud.read().mini_mode;
                {
                    let mut w = hud.write();
                    w.mini_mode = next_mini;
                    w.visible = true;
                }
                let h = if next_mini { 145.0 } else { f64::from(full_height) };
                win.window
                    .set_inner_size(LogicalSize::new(f64::from(full_width), h));
                last_shown_at.set(std::time::Instant::now());
                show_and_activate_hud(&win, full_width);
                bus.publish(MimirEvent::Ui(UiCommand::SetVisibility {
                    open: true,
                    mini_mode: next_mini,
                }));
            }
            "quit_mimir" => {
                trigger_clean_quit(&win, &tray_for_menu, &bus);
            }
            _ => {}
        }
    };

    use_tray_menu_event_handler({
        let mut dispatch = dispatch_menu_id.clone();
        move |event| dispatch(event.id().0.as_str())
    });

    use_muda_event_handler({
        let mut dispatch = dispatch_menu_id;
        move |event| dispatch(event.id().0.as_str())
    });

    // Auto-dismiss popover when clicking outside UNLESS pinned (`AC-025`),
    // and ensure OS CloseRequested exits cleanly off the menu bar.
    use_wry_event_handler({
        let bus = bus.clone();
        let win = win.clone();
        let tray_for_close = tray_handle.clone();
        move |event, _| match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                trigger_clean_quit(&win, &tray_for_close, &bus);
            }
            Event::WindowEvent {
                event: WindowEvent::Focused(false),
                ..
            } => {
                if last_shown_at.read().elapsed() < std::time::Duration::from_millis(600) {
                    return;
                }
                let (is_visible, is_pinned, is_mini) = {
                    let r = hud.read();
                    (r.visible, r.pinned, r.mini_mode)
                };
                if is_visible && !is_pinned {
                    hud.write().visible = false;
                    win.window.set_visible(false);
                    bus.publish(MimirEvent::Ui(UiCommand::SetVisibility {
                        open: false,
                        mini_mode: is_mini,
                    }));
                }
            }
            _ => {}
        }
    });

    // Global push-to-talk shortcut (`Alt+Space` — `REQ-CTX-05`, `AC-011`).
    let _ = use_global_shortcut("alt+space", {
        let bus = bus.clone();
        move |state| {
            if state == HotKeyState::Pressed {
                bus.publish(MimirEvent::Ui(UiCommand::TriggerPushToTalk));
            }
        }
    });

    // Subscribe to `EventBus` with 50 ms coalesced UI batching (`SPEC-07` §8).
    use_future({
        let bus = bus.clone();
        let win = win.clone();
        let tray_for_loop = tray_handle.clone();
        move || {
            let bus = bus.clone();
            let win = win.clone();
            let tray_handle = tray_for_loop.clone();
            async move {
                let mut rx = bus.subscribe();
                loop {
                    let Ok(first) = rx.recv().await else {
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        continue;
                    };
                    let prev_bar = hud.read().menu_bar_state;
                    hud.write().apply_event(first);

                    // Coalesce bursty events within a 50 ms frame window (`<= 20 Hz` max UI wakeups).
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    while let Ok(ev) = rx.try_recv() {
                        hud.write().apply_event(ev);
                    }

                    let (new_bar, has_prompt, is_vis) = {
                        let r = hud.read();
                        (r.menu_bar_state, r.active_prompt.is_some(), r.visible)
                    };
                    if new_bar != prev_bar {
                        if let Some(ref tray) = tray_handle {
                            let _ = tray.set_icon(Some(build_menubar_rgba_icon(new_bar)));
                        }
                    }
                    // Surface non-focus-stealing prompt window if an `AskUser` prompt arrives (`AC-025`).
                    if has_prompt && !is_vis {
                        hud.write().visible = true;
                        win.window.set_visible(true);
                    }
                }
            }
        }
    });

    let snap = hud.read().clone();
    let meet_badge = match (snap.context.mode, snap.context.mute_state) {
        (ContextMode::InMeetingMuted, _) => ("Meet · MUTED", "#f59e0b"),
        (ContextMode::InMeetingUnmuted, MuteState::Unmuted) => ("Meet · LIVE", "#10b981"),
        (ContextMode::InMeetingUnmuted, _) => ("In Call", "#38bdf8"),
        (ContextMode::MeetingUpcoming, _) => ("Meeting Soon", "#a78bfa"),
        _ => ("Ambient", "#64748b"),
    };

    let bus_pin = bus.clone();
    let bus_pause = bus.clone();
    let bus_safe = bus.clone();
    let bus_mini = bus.clone();
    let win_mini = win.clone();
    let bus_hide = bus.clone();
    let win_hide = win.clone();
    let bus_quit = bus.clone();
    let win_quit = win.clone();
    let tray_quit = tray_handle.clone();
    let bus_quit_key = bus.clone();
    let win_quit_key = win.clone();
    let tray_quit_key = tray_handle.clone();
    let win_drag = win.clone();
    let bus_send = bus.clone();

    rsx! {
        div {
            tabindex: "0",
            onkeydown: move |evt| {
                let is_q = matches!(evt.key(), Key::Character(ref s) if s.eq_ignore_ascii_case("q"));
                if is_q && evt.modifiers().meta() {
                    trigger_clean_quit(&win_quit_key, &tray_quit_key, &bus_quit_key);
                }
            },
            style: "font-family: -apple-system, BlinkMacSystemFont, 'SF Pro Text', sans-serif; \
                    background: rgba(15, 23, 42, 0.95); color: #f1f5f9; border: 1px solid rgba(148, 163, 184, 0.22); \
                    border-radius: 14px; display: flex; flex-direction: column; height: 100vh; width: 100vw; \
                    overflow: hidden; box-sizing: border-box; user-select: text; outline: none;",

            // ── ZONE 1: Pinned Top Status & Audio Strip (`SPEC-07` §5) ──
            div {
                style: "padding: 10px 12px; border-bottom: 1px solid rgba(148, 163, 184, 0.16); \
                        background: rgba(30, 41, 59, 0.75); flex-shrink: 0;",
                div {
                    style: "display: flex; align-items: center; justify-content: space-between; gap: 6px;",
                    div {
                        title: "Drag to move Mimir HUD",
                        onmousedown: move |_| {
                            let _ = win_drag.window.drag_window();
                        },
                        style: "display: flex; align-items: center; gap: 6px; font-weight: 600; font-size: 13px; cursor: grab; user-select: none;",
                        span { style: "color: {meet_badge.1};", "●" }
                        span { "Mimir" }
                        span {
                            style: "font-size: 11px; padding: 2px 7px; border-radius: 999px; \
                                    background: rgba(255,255,255,0.08); color: {meet_badge.1};",
                            "{meet_badge.0}"
                        }
                        if snap.context.granola_active {
                            span {
                                style: "font-size: 10px; padding: 2px 6px; border-radius: 999px; \
                                        background: rgba(16, 185, 129, 0.16); color: #34d399;",
                                "Granola ✓"
                            }
                        }
                    }
                    div {
                        style: "display: flex; gap: 4px; align-items: center;",
                        button {
                            title: "Toggle Test Bench",
                            style: if *show_test_bar.read() {
                                "background: rgba(167, 139, 250, 0.25); color: #c4b5fd; border: none; border-radius: 6px; padding: 3px 6px; font-size: 11px; cursor: pointer;"
                            } else {
                                "background: rgba(255,255,255,0.08); color: #e2e8f0; border: none; border-radius: 6px; padding: 3px 6px; font-size: 11px; cursor: pointer;"
                            },
                            onclick: move |_| {
                                let cur = *show_test_bar.read();
                                show_test_bar.set(!cur);
                            },
                            "🧪"
                        }
                        button {
                            title: "Toggle Screen-Share Safe Mode",
                            style: "background: rgba(255,255,255,0.08); color: #e2e8f0; border: none; \
                                    border-radius: 6px; padding: 3px 7px; font-size: 11px; cursor: pointer;",
                            onclick: move |_| {
                                let next = !hud.read().screen_share_safe;
                                hud.write().screen_share_safe = next;
                                bus_safe.publish(MimirEvent::Ui(UiCommand::SetScreenShareSafe { enabled: next }));
                            },
                            if snap.screen_share_safe { "🙈 Safe" } else { "👁" }
                        }
                        button {
                            title: "Toggle Mini ADHD Reel Mode",
                            style: "background: rgba(255,255,255,0.08); color: #e2e8f0; border: none; \
                                    border-radius: 6px; padding: 3px 7px; font-size: 11px; cursor: pointer;",
                            onclick: move |_| {
                                let next = !hud.read().mini_mode;
                                hud.write().mini_mode = next;
                                let h = if next { 145.0 } else { f64::from(full_height) };
                                win_mini.window.set_inner_size(LogicalSize::new(f64::from(full_width), h));
                                bus_mini.publish(MimirEvent::Ui(UiCommand::SetVisibility { open: true, mini_mode: next }));
                            },
                            if snap.mini_mode { "▾" } else { "▴" }
                        }
                        button {
                            title: "Pin HUD open",
                            style: if snap.pinned {
                                "background: rgba(56, 189, 248, 0.25); color: #38bdf8; border: none; border-radius: 6px; padding: 3px 7px; font-size: 11px; cursor: pointer;"
                            } else {
                                "background: rgba(255,255,255,0.08); color: #cbd5e1; border: none; border-radius: 6px; padding: 3px 7px; font-size: 11px; cursor: pointer;"
                            },
                            onclick: move |_| {
                                let next = !hud.read().pinned;
                                hud.write().pinned = next;
                                bus_pin.publish(MimirEvent::Ui(UiCommand::SetPinned { pinned: next }));
                            },
                            "📌"
                        }
                        button {
                            title: "Pause / Resume Microphone",
                            style: if snap.privacy_paused {
                                "background: rgba(239, 68, 68, 0.25); color: #fca5a5; border: none; border-radius: 6px; padding: 3px 7px; font-size: 11px; cursor: pointer;"
                            } else {
                                "background: rgba(255,255,255,0.08); color: #cbd5e1; border: none; border-radius: 6px; padding: 3px 7px; font-size: 11px; cursor: pointer;"
                            },
                            onclick: move |_| {
                                let next = !hud.read().privacy_paused;
                                hud.write().privacy_paused = next;
                                bus_pause.publish(MimirEvent::Ui(UiCommand::SetPrivacyPause { paused: next }));
                            },
                            if snap.privacy_paused { "▶" } else { "⏸" }
                        }
                        button {
                            title: "Hide HUD to Menu Bar",
                            style: "background: rgba(255,255,255,0.08); color: #cbd5e1; border: none; \
                                    border-radius: 6px; padding: 3px 7px; font-size: 11px; font-weight: 700; cursor: pointer;",
                            onclick: move |_| {
                                let is_mini = hud.read().mini_mode;
                                hud.write().visible = false;
                                win_hide.window.set_visible(false);
                                bus_hide.publish(MimirEvent::Ui(UiCommand::SetVisibility {
                                    open: false,
                                    mini_mode: is_mini,
                                }));
                            },
                            "−"
                        }
                        button {
                            title: "Quit Mimir completely (⌘Q)",
                            style: "background: rgba(239, 68, 68, 0.25); color: #fecaca; border: 1px solid rgba(239, 68, 68, 0.45); \
                                    border-radius: 6px; padding: 2px 7px; font-size: 11px; font-weight: 700; cursor: pointer;",
                            onclick: move |_| {
                                trigger_clean_quit(&win_quit, &tray_quit, &bus_quit);
                            },
                            "✕ Quit"
                        }
                    }
                }

                // Event-batched lightweight SVG audio bar visualizer + live mic selector
                div {
                    style: "display: flex; align-items: center; justify-content: space-between; margin-top: 6px; font-size: 11px; color: #94a3b8; gap: 8px;",
                    if available_mics.len() > 1 {
                        {
                            let bus_mic = bus.clone();
                            rsx! {
                                select {
                                    style: "background: rgba(15,23,42,0.85); color: #cbd5e1; border: 1px solid rgba(148,163,184,0.25); \
                                            border-radius: 5px; padding: 2px 5px; font-size: 11px; max-width: 240px;",
                                    onchange: move |e| {
                                        let chosen = e.value();
                                        hud.write().active_mic_name = chosen.clone();
                                        bus_mic.publish(MimirEvent::Ui(UiCommand::SelectMicrophone { device_uid: chosen }));
                                    },
                                    for mic in available_mics.iter() {
                                        option {
                                            key: "{mic}",
                                            value: "{mic}",
                                            selected: *mic == snap.active_mic_name,
                                            "🎙 {mic}"
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        span { "🎙 {snap.active_mic_name}" }
                    }
                    div {
                        style: "display: flex; align-items: flex-end; gap: 2px; height: 14px;",
                        for (idx, level) in snap.rms_bars.iter().enumerate() {
                            {
                                let h_px = (level * 14.0).max(2.0) as u32;
                                let bar_col = if snap.privacy_paused { "#475569" } else if snap.is_speech_active { "#34d399" } else { "#64748b" };
                                rsx! {
                                    span {
                                        key: "{idx}",
                                        style: "display: inline-block; width: 3px; height: {h_px}px; background: {bar_col}; border-radius: 2px;",
                                    }
                                }
                            }
                        }
                    }
                }

                // Optional collapsible interactive Test Bench (`🧪`) for instant live scenario verification
                if *show_test_bar.read() {
                    {
                        let bus_t1 = bus.clone();
                        let bus_t2 = bus.clone();
                        let bus_t3 = bus.clone();
                        let bus_t4 = bus.clone();
                        let bus_t5 = bus.clone();
                        rsx! {
                            div {
                                style: "margin-top: 8px; padding-top: 7px; border-top: 1px dashed rgba(148,163,184,0.2); \
                                        display: flex; flex-wrap: wrap; gap: 4px; font-size: 10.5px;",
                                button {
                                    style: "background: rgba(245,158,11,0.2); color: #fcd34d; border: none; border-radius: 5px; padding: 3px 6px; cursor: pointer;",
                                    onclick: move |_| {
                                        bus_t1.publish(MimirEvent::Ui(UiCommand::SimulateMeetState { in_call: true, muted: Some(true) }));
                                    },
                                    "Sim: Meet Muted"
                                }
                                button {
                                    style: "background: rgba(16,185,129,0.2); color: #6ee7b7; border: none; border-radius: 5px; padding: 3px 6px; cursor: pointer;",
                                    onclick: move |_| {
                                        bus_t2.publish(MimirEvent::Ui(UiCommand::SimulateMeetState { in_call: true, muted: Some(false) }));
                                    },
                                    "Sim: Meet Live"
                                }
                                button {
                                    style: "background: rgba(148,163,184,0.16); color: #cbd5e1; border: none; border-radius: 5px; padding: 3px 6px; cursor: pointer;",
                                    onclick: move |_| {
                                        bus_t3.publish(MimirEvent::Ui(UiCommand::SimulateMeetState { in_call: false, muted: None }));
                                    },
                                    "Sim: End Call"
                                }
                                button {
                                    style: "background: rgba(239,68,68,0.2); color: #fca5a5; border: none; border-radius: 5px; padding: 3px 6px; cursor: pointer;",
                                    onclick: move |_| {
                                        bus_t4.publish(MimirEvent::Ui(UiCommand::SimulateSpokenUtterance {
                                            raw_speech: "Hold on, my PIN is four eight two nine".to_string(),
                                        }));
                                    },
                                    "Sim: PIN Guard"
                                }
                                button {
                                    style: "background: rgba(56,189,248,0.2); color: #7dd3fc; border: none; border-radius: 5px; padding: 3px 6px; cursor: pointer;",
                                    onclick: move |_| {
                                        bus_t5.publish(MimirEvent::Ui(UiCommand::SimulateSpokenUtterance {
                                            raw_speech: "Mimir, show me Rust Dioxus desktop tray icon".to_string(),
                                        }));
                                    },
                                    "Sim: Show-Me Search"
                                }
                            }
                        }
                    }
                }
            }

            // ── ZONE 2: Scrollable Live Interpretation, Skills & Transcript Stream ──
            if !snap.mini_mode {
                div {
                    style: "display: flex; gap: 6px; padding: 6px 12px; border-bottom: 1px solid rgba(148,163,184,0.12); font-size: 11px; flex-shrink: 0;",
                    for (tab, label) in [
                        (StreamFilterTab::All, "All"),
                        (StreamFilterTab::Transcript, "Transcript"),
                        (StreamFilterTab::Context, "Context"),
                        (StreamFilterTab::Skills, "Skills"),
                    ] {
                        button {
                            key: "{label}",
                            style: if snap.active_tab == tab {
                                "background: rgba(56,189,248,0.2); color: #38bdf8; border: none; border-radius: 6px; padding: 3px 8px; cursor: pointer;"
                            } else {
                                "background: transparent; color: #94a3b8; border: none; border-radius: 6px; padding: 3px 8px; cursor: pointer;"
                            },
                            onclick: move |_| hud.write().active_tab = tab,
                            "{label}"
                        }
                    }
                }

                div {
                    style: "flex: 1; overflow-y: auto; padding: 10px 12px; display: flex; flex-direction: column; gap: 8px; font-size: 12.5px;",

                    for notice in snap.shield_notices.iter() {
                        div {
                            style: "padding: 6px 8px; border-radius: 8px; background: rgba(245, 158, 11, 0.14); color: #fcd34d; font-size: 11px;",
                            "🛡 {notice}"
                        }
                    }

                    if matches!(snap.active_tab, StreamFilterTab::All | StreamFilterTab::Context) {
                        for card in snap.context_cards.iter().take(4) {
                            {
                                let target_clone = card.open_target.clone();
                                let bus_open = bus.clone();
                                let snip = if snap.screen_share_safe {
                                    "Preview hidden (Screen-Share Safe Mode)".to_string()
                                } else {
                                    card.snippet.as_str().to_string()
                                };
                                rsx! {
                                    div {
                                        key: "{card.id}",
                                        style: "padding: 8px 10px; border-radius: 8px; background: rgba(30, 41, 59, 0.9); border: 1px solid rgba(56, 189, 248, 0.22); cursor: pointer;",
                                        onclick: move |_| {
                                            bus_open.publish(MimirEvent::Ui(UiCommand::OpenContextTarget(target_clone.clone())));
                                        },
                                        div {
                                            style: "display: flex; justify-content: space-between; font-weight: 600; color: #7dd3fc; font-size: 12px;",
                                            span { "📎 {card.title}" }
                                            span { "↗" }
                                        }
                                        div {
                                            style: "color: #94a3b8; font-size: 11px; margin-top: 3px;",
                                            "{snip}"
                                        }
                                    }
                                }
                            }
                        }
                    }

                    if matches!(snap.active_tab, StreamFilterTab::All | StreamFilterTab::Skills) {
                        for pill in snap.skill_pills.iter() {
                            div {
                                style: "padding: 7px 10px; border-radius: 8px; background: rgba(16, 185, 129, 0.14); border: 1px solid rgba(16, 185, 129, 0.28);",
                                div { style: "font-size: 11px; font-weight: 600; color: #34d399;", "⚡ SKILL · {pill.skill_id}" }
                                div { style: "font-size: 12px; color: #e2e8f0; margin-top: 2px;", "{pill.summary}" }
                            }
                        }
                    }

                    if matches!(snap.active_tab, StreamFilterTab::All | StreamFilterTab::Transcript) {
                        for note in snap.interpretations.iter().rev().take(2).rev() {
                            div {
                                style: "font-size: 11px; color: #a78bfa;",
                                "✦ Mimir organized: {note}"
                            }
                        }
                        for row in snap.utterances.iter() {
                            div {
                                key: "{row.utterance_id}",
                                style: if row.is_partial {
                                    "padding: 6px 8px; border-radius: 8px; background: rgba(255,255,255,0.03); opacity: 0.78;"
                                } else {
                                    "padding: 6px 8px; border-radius: 8px; background: rgba(255,255,255,0.05);"
                                },
                                div {
                                    style: "font-size: 10px; font-weight: 600; color: #94a3b8; margin-bottom: 2px;",
                                    "{row.badge}"
                                    if row.is_partial { " · live…" }
                                }
                                div { style: "color: #f8fafc; line-height: 1.38;", "{row.text}" }
                            }
                        }
                        for reply in snap.assistant_replies.iter() {
                            div {
                                style: "padding: 8px 10px; border-radius: 8px; background: rgba(56, 189, 248, 0.12); border-left: 3px solid #38bdf8;",
                                div { style: "font-size: 10px; font-weight: 700; color: #38bdf8; margin-bottom: 3px;", "🤖 MIMIR" }
                                div { style: "color: #f1f5f9; white-space: pre-wrap;", "{reply}" }
                            }
                        }
                    }
                }

                // Inline interactive `AskUser` prompt box (`SPEC-06`, `SPEC-07` §7)
                if let Some(prompt) = snap.active_prompt.clone() {
                    div {
                        style: "margin: 0 10px 8px 10px; padding: 10px; border-radius: 10px; \
                                background: rgba(30, 58, 138, 0.85); border: 1px solid #60a5fa; flex-shrink: 0;",
                        div { style: "font-size: 12px; font-weight: 700; color: #bfdbfe;", "🤖 {prompt.title}" }
                        div { style: "font-size: 11.5px; color: #e2e8f0; margin: 4px 0 8px 0;", "{prompt.body}" }
                        div {
                            style: "display: flex; flex-wrap: wrap; gap: 6px;",
                            for opt in prompt.options.iter() {
                                {
                                    let pid = prompt.prompt_id.clone();
                                    let oid = opt.id.clone();
                                    let bus_opt = bus.clone();
                                    rsx! {
                                        button {
                                            key: "{oid}",
                                            style: "background: #38bdf8; color: #0f172a; font-weight: 600; border: none; \
                                                    border-radius: 6px; padding: 4px 10px; font-size: 11.5px; cursor: pointer;",
                                            onclick: move |_| {
                                                hud.write().active_prompt = None;
                                                bus_opt.publish(MimirEvent::Ui(UiCommand::ResolveUserPrompt {
                                                    prompt_id: pid.clone(),
                                                    selected_option_id: Some(oid.clone()),
                                                    free_text: None,
                                                }));
                                            },
                                            "{opt.label}"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // Quiet text input fallback
                div {
                    style: "padding: 6px 10px; border-top: 1px solid rgba(148,163,184,0.14); display: flex; gap: 6px; flex-shrink: 0;",
                    input {
                        style: "flex: 1; background: rgba(15,23,42,0.8); color: #f8fafc; border: 1px solid rgba(148,163,184,0.28); \
                                border-radius: 7px; padding: 5px 8px; font-size: 12px; outline: none;",
                        placeholder: "Ask Mimir or type 'Mimir, show me...'",
                        value: "{input_draft}",
                        oninput: move |e| input_draft.set(e.value()),
                    }
                    button {
                        style: "background: #0284c7; color: white; border: none; border-radius: 7px; padding: 5px 10px; font-size: 12px; cursor: pointer;",
                        onclick: move |_| {
                            let text = input_draft.read().trim().to_string();
                            if !text.is_empty() {
                                input_draft.set(String::new());
                                bus_send.publish(MimirEvent::Ui(UiCommand::SubmitTextPrompt { raw_text: text }));
                            }
                        },
                        "Send"
                    }
                }
            }

            // ── ZONE 3: Pinned Bottom "ADHD Context Reel" (`SPEC-04`, `SPEC-07` §6, `AC-024`) ──
            div {
                style: "padding: 9px 12px; background: linear-gradient(180deg, rgba(30,41,59,0.96), rgba(15,23,42,0.99)); \
                        border-top: 2px solid rgba(56, 189, 248, 0.42); flex-shrink: 0; font-size: 11.5px; line-height: 1.35;",
                div {
                    style: "display: flex; justify-content: space-between; gap: 6px; font-weight: 700; color: #f8fafc;",
                    span { "🧭 NOW · {snap.adhd_reel.right_now}" }
                }
                div {
                    style: "color: #94a3b8; margin-top: 3px; cursor: pointer;",
                    onclick: move |_| {
                        let cur = hud.read().show_breadcrumbs;
                        hud.write().show_breadcrumbs = !cur;
                    },
                    "↩ FROM · {snap.adhd_reel.where_we_came_from}"
                }
                if snap.show_breadcrumbs && !snap.breadcrumb_history.is_empty() {
                    div {
                        style: "margin-top: 4px; padding: 4px 8px; background: rgba(15,23,42,0.8); border-radius: 6px; color: #cbd5e1; font-size: 10.5px;",
                        for (idx, bc) in snap.breadcrumb_history.iter().enumerate() {
                            div { key: "{idx}", "• {bc}" }
                        }
                    }
                }
                if !snap.adhd_reel.active_threads.is_empty() {
                    div {
                        style: "color: #38bdf8; margin-top: 3px; font-size: 11px;",
                        "◦ OPEN · {snap.adhd_reel.active_threads.join(\" · \")}"
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mimir_core::GuardedText;

    #[test]
    fn replaces_streaming_partials_in_place_and_suppresses_hidden_telemetry_ac024_ac026() {
        let mut hud = HudStateModel::default();
        assert!(!hud.visible);

        // AC-026: Telemetry ignored when hidden!
        let before = hud.rms_bars;
        hud.apply_event(MimirEvent::Audio(AudioEvent::Telemetry {
            rms_db: -6.0,
            vad_probability: 0.95,
            is_speech: true,
        }));
        assert_eq!(hud.rms_bars, before);

        // Open HUD -> partial then final shares `UtteranceId` with zero duplicate rows (`AC-024`)!
        hud.apply_event(MimirEvent::Ui(UiCommand::SetVisibility {
            open: true,
            mini_mode: false,
        }));
        let uid = UtteranceId::new();
        let partial_gt = GuardedText::__new_from_speech_guard("Mimir show".to_string(), Vec::new());
        let final_gt = GuardedText::__new_from_speech_guard(
            "Mimir, show me Dioxus docs.".to_string(),
            Vec::new(),
        );

        hud.apply_event(MimirEvent::Transcript(TranscriptEvent::Partial {
            utterance_id: uid.clone(),
            text: partial_gt,
            confirmed_prefix: GuardedText::default(),
            volatile_tail: GuardedText::default(),
            revision: 0,
            emitted_at_ms: 100,
        }));
        assert_eq!(hud.utterances.len(), 1);
        assert!(hud.utterances[0].is_partial);

        hud.apply_event(MimirEvent::Transcript(TranscriptEvent::Final {
            utterance_id: uid,
            text: final_gt,
            quarantined_secret: false,
            language: "en".to_string(),
            words: Vec::new(),
            started_at_ms: 0,
            ended_at_ms: 500,
            audio_path: None,
            engine_id: "parakeet-coreml".to_string(),
            inference_ms: 15,
        }));
        assert_eq!(hud.utterances.len(), 1);
        assert!(!hud.utterances[0].is_partial);
        assert_eq!(hud.utterances[0].text, "Mimir, show me Dioxus docs.");

        // Verify all 8 menu bar icon states generate valid 32x32 RGBA buffers (`AC-023`).
        for state in [
            MenuBarState::IdleListening,
            MenuBarState::ActiveSpeech,
            MenuBarState::InMeetingUnmuted,
            MenuBarState::InMeetingMuted,
            MenuBarState::ThinkingOrAction,
            MenuBarState::PromptWaiting,
            MenuBarState::PausedPrivacy,
            MenuBarState::MicError,
        ] {
            let bytes = render_menubar_rgba_bytes(state);
            assert_eq!(bytes.len(), 32 * 32 * 4);
            #[cfg(feature = "desktop-shell")]
            {
                let _icon = build_menubar_rgba_icon(state);
            }
        }
    }
}
