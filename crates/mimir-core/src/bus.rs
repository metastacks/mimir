use crate::events::MimirEvent;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::broadcast;

/// Central typed event bus (`SPEC-00`, `REQ-ARCH-02`, `REQ-AUD-05`).
///
/// Uses lock-free atomic flags for `ui_visible` and `privacy_paused` so hot audio
/// loops check visibility in O(1) without touching a mutex or waking UI tasks.
#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<MimirEvent>,
    ui_visible: Arc<AtomicBool>,
    mini_mode: Arc<AtomicBool>,
    privacy_paused: Arc<AtomicBool>,
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity.max(64));
        Self {
            tx,
            ui_visible: Arc::new(AtomicBool::new(false)),
            mini_mode: Arc::new(AtomicBool::new(false)),
            privacy_paused: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn publish(&self, event: MimirEvent) -> usize {
        if let MimirEvent::Ui(cmd) = &event {
            match cmd {
                crate::events::UiCommand::SetVisibility { open, mini_mode } => {
                    self.ui_visible.store(*open, Ordering::Relaxed);
                    self.mini_mode.store(*mini_mode, Ordering::Relaxed);
                }
                crate::events::UiCommand::SetPrivacyPause { paused } => {
                    self.privacy_paused.store(*paused, Ordering::Relaxed);
                }
                _ => {}
            }
        }
        self.tx.send(event).unwrap_or(0)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<MimirEvent> {
        self.tx.subscribe()
    }

    pub fn is_ui_visible(&self) -> bool {
        self.ui_visible.load(Ordering::Relaxed)
    }

    pub fn is_mini_mode(&self) -> bool {
        self.mini_mode.load(Ordering::Relaxed)
    }

    pub fn set_ui_visible(&self, visible: bool) {
        self.ui_visible.store(visible, Ordering::Relaxed);
    }

    pub fn is_privacy_paused(&self) -> bool {
        self.privacy_paused.load(Ordering::Relaxed)
    }

    pub fn set_privacy_paused(&self, paused: bool) {
        self.privacy_paused.store(paused, Ordering::Relaxed);
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(1024)
    }
}
