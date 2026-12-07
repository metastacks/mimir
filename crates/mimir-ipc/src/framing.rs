//! Length-prefixed JSON framing over async byte streams (`REQ-IPC-01`).
//!
//! Wire format: a 4-byte big-endian `u32` payload length followed by that many
//! bytes of UTF-8 JSON. A hard cap ([`MAX_FRAME_BYTES`]) protects the daemon
//! from hostile or corrupted peers advertising giant frames.

use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Hard cap on a single frame payload (4 MiB). `UiSnapshot`/`MimirEvent` frames
/// are a few KiB in practice; anything larger is corruption or abuse.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

const LENGTH_PREFIX_BYTES: usize = 4;

/// Serialize `frame` and write it as one length-prefixed JSON frame.
pub async fn write_frame<W, F>(writer: &mut W, frame: &F) -> Result<()>
where
    W: AsyncWrite + Unpin,
    F: Serialize,
{
    let payload =
        serde_json::to_vec(frame).with_context(|| "serialize IPC frame to JSON payload")?;
    write_payload(writer, &payload).await
}

/// Write an already-serialized JSON payload as one length-prefixed frame.
///
/// The daemon hot path uses this so each outbound event is serialized exactly
/// once (in [`crate::daemon`]) and fanned out to every attached client as raw
/// bytes.
pub async fn write_payload<W>(writer: &mut W, payload: &[u8]) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    if payload.len() > MAX_FRAME_BYTES {
        bail!(
            "IPC frame payload too large: {} bytes (max {MAX_FRAME_BYTES})",
            payload.len()
        );
    }
    let prefix = (payload.len() as u32).to_be_bytes();
    writer.write_all(&prefix).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Read one length-prefixed JSON frame and deserialize it.
///
/// A closed peer surfaces as an `UnexpectedEof` error which callers treat as a
/// normal disconnect; an advertised length above [`MAX_FRAME_BYTES`] is an
/// error the daemon treats as a hostile peer.
pub async fn read_frame<R, F>(reader: &mut R) -> Result<F>
where
    R: AsyncRead + Unpin,
    F: DeserializeOwned,
{
    let payload = read_payload(reader).await?;
    serde_json::from_slice(&payload)
        .with_context(|| format!("decode {} byte IPC frame payload", payload.len()))
}

/// Read one length-prefixed frame, returning the raw JSON payload bytes.
pub async fn read_payload<R>(reader: &mut R) -> Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let mut prefix = [0u8; LENGTH_PREFIX_BYTES];
    reader
        .read_exact(&mut prefix)
        .await
        .context("read IPC frame length prefix (peer closed?)")?;
    let len = u32::from_be_bytes(prefix) as usize;
    if len > MAX_FRAME_BYTES {
        bail!("IPC frame length {len} exceeds cap {MAX_FRAME_BYTES}");
    }
    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .await
        .context("read IPC frame payload")?;
    Ok(payload)
}

/// Helper for tests and diagnostics: encode a frame the same way the writer
/// does, without touching a stream.
pub fn encode_payload<F: Serialize>(frame: &F) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(frame)?)
}

/// Helper for tests: interpret a raw payload without touching a stream.
pub fn decode_payload<F: DeserializeOwned>(payload: &[u8]) -> Result<F> {
    Ok(serde_json::from_slice(payload)?)
}

/// Guard against accidentally shrinking the cap below the largest legal frame
/// we ever expect to emit.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ClientFrame, ClientKind, IPC_PROTOCOL_VERSION, ServerFrame};
    use mimir_core::{MenuBarState, UiSnapshot};
    use tokio::io::duplex;

    async fn round_trip<F>(frame: F) -> anyhow::Result<()>
    where
        F: Serialize + DeserializeOwned,
    {
        let (mut client, mut server) = duplex(64 * 1024);
        write_frame(&mut client, &frame).await?;
        let back: F = read_frame(&mut server).await?;
        let a = serde_json::to_string(&frame)?;
        let b = serde_json::to_string(&back)?;
        assert_eq!(a, b);
        Ok(())
    }

    #[tokio::test]
    async fn frames_round_trip_over_duplex() -> anyhow::Result<()> {
        round_trip(ClientFrame::Hello {
            protocol_version: IPC_PROTOCOL_VERSION,
            client_id: "client-7".to_string(),
            client_kind: ClientKind::Hud,
        })
        .await?;
        round_trip(ClientFrame::Command {
            seq: 3,
            command: mimir_core::UiCommand::TriggerPushToTalk,
        })
        .await?;
        round_trip(ServerFrame::Pong { seq: 3 }).await?;
        round_trip(ServerFrame::Bye {
            reason: "test".to_string(),
        })
        .await?;
        round_trip(ServerFrame::Event {
            event: mimir_core::MimirEvent::MenuBarChanged(MenuBarState::PausedPrivacy),
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn large_snapshot_round_trips() -> anyhow::Result<()> {
        let mut snapshot = UiSnapshot::default();
        for i in 0..500 {
            snapshot.interpretations.push(format!("note {i}"));
        }
        let (mut a, mut b) = duplex(1024 * 1024);
        write_frame(&mut a, &ServerFrame::Snapshot { snapshot: Box::new(snapshot) }).await?;
        let back: ServerFrame = read_frame(&mut b).await?;
        match back {
            ServerFrame::Snapshot { snapshot } => assert_eq!(snapshot.interpretations.len(), 500),
            other => panic!("expected Snapshot, got {other:?}"),
        }
        Ok(())
    }

    #[tokio::test]
    async fn oversize_advertised_length_rejected() -> anyhow::Result<()> {
        let (mut a, mut b) = duplex(1024);
        let evil = ((MAX_FRAME_BYTES + 1) as u32).to_be_bytes();
        a.write_all(&evil).await?;
        let res = read_frame::<_, ServerFrame>(&mut b).await;
        assert!(res.is_err(), "oversize frame must be rejected");
        assert!(
            res.unwrap_err().to_string().contains("exceeds cap"),
            "error should mention the cap"
        );
        Ok(())
    }

    #[tokio::test]
    async fn garbage_payload_rejected() -> anyhow::Result<()> {
        let (mut a, mut b) = duplex(1024);
        let garbage = b"this is not json at all";
        a.write_all(&(garbage.len() as u32).to_be_bytes()).await?;
        a.write_all(garbage).await?;
        let res = read_frame::<_, ServerFrame>(&mut b).await;
        assert!(res.is_err(), "garbage payload must fail to decode");
        Ok(())
    }

    #[tokio::test]
    async fn truncated_prefix_reports_eof() -> anyhow::Result<()> {
        let (mut a, mut b) = duplex(1024);
        a.write_all(&[0u8, 0]).await?; // partial prefix then drop
        drop(a);
        let res = read_frame::<_, ServerFrame>(&mut b).await;
        assert!(res.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn zero_length_frame_decodes_as_error_not_hang() -> anyhow::Result<()> {
        let (mut a, mut b) = duplex(1024);
        a.write_all(&0u32.to_be_bytes()).await?;
        let res = read_frame::<_, ServerFrame>(&mut b).await;
        assert!(res.is_err(), "empty payload is not a valid frame");
        Ok(())
    }

    #[test]
    fn payload_helpers_round_trip() -> anyhow::Result<()> {
        let frame = ServerFrame::Ack { seq: 12 };
        let payload = encode_payload(&frame)?;
        let back: ServerFrame = decode_payload(&payload)?;
        match back {
            ServerFrame::Ack { seq } => assert_eq!(seq, 12),
            other => panic!("expected Ack, got {other:?}"),
        }
        Ok(())
    }
}
