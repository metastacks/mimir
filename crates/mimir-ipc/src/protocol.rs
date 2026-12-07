//! Wire protocol types for the `mimird` Unix-socket IPC link (`SPEC-00`
//! `REQ-IPC-01`/`REQ-IPC-02`, `ADR-009`).
//!
//! The protocol is a symmetric pair of frame enums ([`ClientFrame`] client ->
//! daemon, [`ServerFrame`] daemon -> client) carried as length-prefixed JSON
//! (see [`crate::framing`]). Only already-guarded, `serde`-serializable
//! `mimir_core` types cross the wire: `UiCommand` in, `UiSnapshot` +
//! `MimirEvent` deltas out. Raw unscreened STT strings never appear here
//! (`REQ-GRD-01`).

use mimir_core::{MimirEvent, UiCommand, UiSnapshot};
use serde::{Deserialize, Serialize};

/// Version of the `mimir-ipc` wire protocol. The handshake rejects mismatches
/// with a [`ServerFrame::Bye`] so incompatible daemon/client pairs fail loudly
/// instead of silently corrupting frames.
pub const IPC_PROTOCOL_VERSION: u32 = 1;

/// The kind of attaching client, for diagnostics and daemon-side policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientKind {
    /// The persistent `< 8 MB` menu-bar tray stub.
    Tray,
    /// The ephemeral Dioxus popover HUD process.
    Hud,
    /// The `mimir` CLI / TUI.
    Cli,
    /// Test harness / automation attach.
    Harness,
}

/// Frames sent from an attaching client to the `mimird` daemon.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ClientFrame {
    /// Mandatory first frame on every new connection.
    Hello {
        protocol_version: u32,
        client_id: String,
        client_kind: ClientKind,
    },
    /// A `UiCommand` to forward onto the daemon-side `mimir_core::EventBus`.
    /// Acknowledged by [`ServerFrame::Ack`] with the same `seq`.
    Command {
        seq: u64,
        command: UiCommand,
    },
    /// Liveness probe; answered by [`ServerFrame::Pong`] with the same `seq`.
    Ping {
        seq: u64,
    },
    /// Explicit snapshot re-hydration request; answered by the next
    /// [`ServerFrame::Snapshot`] frame.
    GetSnapshot {
        seq: u64,
    },
}

/// Frames sent from the `mimird` daemon to an attached client.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ServerFrame {
    /// Handshake confirmation sent immediately after a valid [`ClientFrame::Hello`].
    HelloAck {
        protocol_version: u32,
        server_version: String,
    },
    /// Full-fidelity hydration state: sent right after `HelloAck` on attach and
    /// in response to [`ClientFrame::GetSnapshot`]. Boxed because
    /// `UiSnapshot` dwarfs the other variants (serde treats the box as
    /// transparent, so the wire format is unchanged).
    Snapshot {
        snapshot: Box<UiSnapshot>,
    },
    /// Live `MimirEvent` delta streamed while at least one client is attached.
    Event {
        event: MimirEvent,
    },
    /// Confirmation that [`ClientFrame::Command`] `{seq}` was published onto the
    /// daemon `EventBus`.
    Ack {
        seq: u64,
    },
    /// Answer to [`ClientFrame::Ping`] `{seq}`.
    Pong {
        seq: u64,
    },
    /// Polite disconnect notice (e.g., protocol version mismatch).
    Bye {
        reason: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use mimir_core::MenuBarState;

    /// Every `ClientFrame` variant survives a JSON round-trip.
    #[test]
    fn client_frames_round_trip() {
        let frames = vec![
            ClientFrame::Hello {
                protocol_version: IPC_PROTOCOL_VERSION,
                client_id: "ipc-1".to_string(),
                client_kind: ClientKind::Tray,
            },
            ClientFrame::Command {
                seq: 7,
                command: UiCommand::SetPrivacyPause { paused: true },
            },
            ClientFrame::Ping { seq: 8 },
            ClientFrame::GetSnapshot { seq: 9 },
        ];
        for frame in frames {
            let json = serde_json::to_string(&frame).expect("serialize ClientFrame");
            let back: ClientFrame = serde_json::from_str(&json).expect("deserialize ClientFrame");
            assert_eq!(
                serde_json::to_string(&back).expect("re-serialize"),
                json,
                "round-trip must be stable"
            );
        }
    }

    /// Every `ServerFrame` variant survives a JSON round-trip (events expressed
    /// through their debug form because `MimirEvent` is not `PartialEq`).
    #[test]
    fn server_frames_round_trip() {
        let snapshot = UiSnapshot {
            menu_bar_state: MenuBarState::ActiveSpeech,
            ..UiSnapshot::default()
        };
        let frames: Vec<ServerFrame> = vec![
            ServerFrame::HelloAck {
                protocol_version: IPC_PROTOCOL_VERSION,
                server_version: "0.1.0".to_string(),
            },
            ServerFrame::Snapshot { snapshot: Box::new(snapshot) },
            ServerFrame::Event {
                event: MimirEvent::MenuBarChanged(MenuBarState::ThinkingOrAction),
            },
            ServerFrame::Ack { seq: 42 },
            ServerFrame::Pong { seq: 43 },
            ServerFrame::Bye {
                reason: "version mismatch".to_string(),
            },
        ];
        for frame in frames {
            let json = serde_json::to_string(&frame).expect("serialize ServerFrame");
            let back: ServerFrame = serde_json::from_str(&json).expect("deserialize ServerFrame");
            assert_eq!(
                serde_json::to_string(&back).expect("re-serialize"),
                json,
                "round-trip must be stable"
            );
        }
    }
}
