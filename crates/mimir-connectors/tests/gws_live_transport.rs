//! Integration tests for the live Google Workspace transport (`SPEC-05`, `REQ-CON-06`):
//! in-process OAuth2 refresh-token exchange against `~/.config/gws/credentials.enc`
//! (AES-256-GCM + `.encryption_key`), cached access tokens, and the read-only
//! Calendar `events.list` / Drive `files.list` / Gmail `messages.list` helpers —
//! all exercised end-to-end over a local `tokio::net::TcpListener` mock HTTP server
//! with the real reqwest/rustls client stack. Zero `gws` CLI subprocesses (`ADR-006`).

mod common;

use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::{DateTime, Duration, Utc};
use common::{spawn_mock_http_server, MockHttpResponse, RecordedRequest};
use mimir_connectors::{
    GoogleWorkspaceCrateConnector, GwsTransportBackend, LiveGwsHttpTransport,
};
use mimir_guard::SpeechGuard;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

/// Deterministic 32-byte AES key shared between `.encryption_key` and the cipher.
const TEST_AES_KEY: [u8; 32] = [0x5Au8; 32];

/// Writes a gws-compatible `credentials.enc` (12-byte nonce || AES-256-GCM ciphertext)
/// plus the base64 `.encryption_key` file into `dir`, mirroring the gws CLI layout.
fn write_encrypted_credentials(dir: &Path) {
    let plaintext = serde_json::json!({
        "client_id": "test-client-id.apps.googleusercontent.com",
        "client_secret": "test-client-secret",
        "refresh_token": "test-refresh-token",
    })
    .to_string();
    let nonce_bytes = [0x2Bu8; 12];
    let cipher = Aes256Gcm::new_from_slice(&TEST_AES_KEY).unwrap();
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), plaintext.as_bytes())
        .expect("encrypting test credentials");
    let mut file = nonce_bytes.to_vec();
    file.extend_from_slice(&ciphertext);
    std::fs::write(dir.join(".encryption_key"), B64.encode(TEST_AES_KEY)).unwrap();
    std::fs::write(dir.join("credentials.enc"), file).unwrap();
}

fn rfc3339(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[tokio::test]
async fn live_gws_oauth_refresh_calendar_drive_gmail_over_mock_server() {
    let (base_url, log) = spawn_mock_http_server(Arc::new(|req: &RecordedRequest| {
        route_gws_mock(req)
    }))
    .await;

    let dir = TempDir::new().unwrap();
    let config_dir = dir.path().join("gws");
    std::fs::create_dir_all(&config_dir).unwrap();
    write_encrypted_credentials(&config_dir);

    let transport = Arc::new(
        LiveGwsHttpTransport::new()
            .with_token_url(format!("{base_url}/token"))
            .with_api_base_url(base_url.clone()),
    );
    assert!(transport.is_authenticated(&config_dir));

    let guard = Arc::new(SpeechGuard::default());
    let connector = GoogleWorkspaceCrateConnector::new(
        config_dir.clone(),
        BTreeMap::new(),
        None,
        transport.clone(),
        guard,
    );

    let now = Utc::now();
    let now_ms = now.timestamp_millis();

    // ---- Calendar: read-only upcoming events (calendar -> events.list) ----
    let events = connector
        .list_upcoming_calendar_events(now_ms, None, 10)
        .await
        .expect("calendar events.list should succeed");

    // All-day and cancelled events are skipped; declined attendees filtered.
    assert_eq!(events.len(), 2, "expected 2 timed+confirmed events, got {events:?}");
    let qbr = &events[0];
    assert_eq!(qbr.title, "Panther Lake QBR Sync");
    assert_eq!(qbr.attendees, vec!["kelly@example.com", "dana@example.com"]);
    assert_eq!(
        qbr.meeting_url.as_deref(),
        Some("https://meet.google.com/qbr-sync-9")
    );
    let expected_start = (now + Duration::minutes(5)).timestamp_millis();
    let expected_end = (now + Duration::minutes(65)).timestamp_millis();
    assert!((qbr.start_ms - expected_start).abs() < 2_000, "start mismatch");
    assert!((qbr.end_ms - expected_end).abs() < 2_000, "end mismatch");
    assert_eq!(qbr.status, "confirmed");

    let zoom = &events[1];
    assert_eq!(zoom.title, "Vendor Deep Dive");
    assert_eq!(
        zoom.meeting_url.as_deref(),
        Some("https://zoom.us/j/987654321"),
        "description conferencing link should be extracted"
    );

    // ---- Drive: read-only files.list ----
    let files = connector
        .list_drive_files(
            None,
            Some("Panther Lake"),
            &[
                "application/vnd.google-apps.document",
                "application/vnd.google-apps.spreadsheet",
            ],
            5,
        )
        .await
        .expect("drive files.list should succeed");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, "H1/Q3 Enablement Matrix");
    assert_eq!(files[0].id, "sheet_enablement_1");
    assert_eq!(files[0].mime_type, "application/vnd.google-apps.spreadsheet");

    // ---- Gmail: read-only messages.list + messages.get?format=metadata ----
    let messages = connector
        .list_gmail_messages("Panther Lake", None, 2)
        .await
        .expect("gmail messages.list should succeed");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].id, "msg_42");
    assert_eq!(messages[0].thread_id, "th_42");
    assert_eq!(messages[0].subject, "Re: Panther Lake Server Rack");
    assert_eq!(messages[0].internal_date_ms, Some(1_767_000_000_000));
    assert!(messages[0].snippet.contains("Preston confirmed"));

    // ---- HTTP-level assertions on the mock server's request log ----
    let requests = log.lock().unwrap().clone();
    let token_requests: Vec<&RecordedRequest> = requests
        .iter()
        .filter(|r| r.method == "POST" && r.path == "/token")
        .collect();
    assert_eq!(
        token_requests.len(),
        1,
        "OAuth refresh-token exchange should have run exactly once (token cache), got {}",
        token_requests.len()
    );
    let token_req = token_requests[0];
    assert!(token_req.body.contains("grant_type=refresh_token"));
    assert!(token_req.body.contains("client_id=test-client-id.apps.googleusercontent.com"));
    assert!(token_req.body.contains("refresh_token=test-refresh-token"));

    let calendar_req = requests
        .iter()
        .find(|r| r.method == "GET" && r.path.starts_with("/calendar/v3/calendars/primary/events"))
        .expect("calendar events.list should have been called");
    assert_eq!(
        calendar_req.header("authorization"),
        Some("Bearer mock-access-token"),
        "calendar request must carry the refreshed bearer token"
    );
    assert!(calendar_req.path.contains("singleEvents=true"));
    assert!(calendar_req.path.contains("orderBy=startTime"));
    assert!(calendar_req.path.contains("timeMin="));
    assert!(calendar_req.path.contains("maxResults=10"));

    let drive_req = requests
        .iter()
        .find(|r| r.method == "GET" && r.path.starts_with("/drive/v3/files"))
        .expect("drive files.list should have been called");
    assert!(drive_req.path.contains("name+contains+%27Panther+Lake%27"));
    assert!(drive_req.path.contains("trashed+%3D+false"));

    let gmail_list_req = requests
        .iter()
        .find(|r| r.method == "GET" && r.path.starts_with("/gmail/v1/users/me/messages?"))
        .expect("gmail messages.list should have been called");
    assert!(gmail_list_req.path.contains("q=Panther+Lake"));

    // ---- Token cache: a second calendar call must NOT re-exchange the token. ----
    let before = requests.len();
    connector
        .list_upcoming_calendar_events(now_ms, None, 10)
        .await
        .expect("second calendar call should succeed");
    let after = log.lock().unwrap().len();
    assert_eq!(after, before + 1, "only the calendar GET should hit the server again");

    // ---- Explicit cache invalidation forces a fresh exchange. ----
    transport.clear_token_cache(&config_dir).await;
    connector
        .list_upcoming_calendar_events(now_ms, None, 10)
        .await
        .expect("post-cache-clear calendar call should succeed");
    let token_requests_after = log
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "POST" && r.path == "/token")
        .count();
    assert_eq!(token_requests_after, 2, "clear_token_cache must force re-exchange");
}

#[tokio::test]
async fn live_gws_oauth_error_surfaces_bounded_detail() {
    let (base_url, _log) = spawn_mock_http_server(Arc::new(|_req: &RecordedRequest| {
        MockHttpResponse::json(
            400,
            r#"{"error": "invalid_grant", "error_description": "Bad refresh token"}"#,
        )
    }))
    .await;

    let dir = TempDir::new().unwrap();
    let config_dir = dir.path().join("gws");
    std::fs::create_dir_all(&config_dir).unwrap();
    // Refresh token value mismatches what the mock rejects; any exchange fails 400.
    write_encrypted_credentials(&config_dir);

    let connector = GoogleWorkspaceCrateConnector::new(
        config_dir,
        BTreeMap::new(),
        None,
        Arc::new(LiveGwsHttpTransport::new().with_token_url(format!("{base_url}/token"))),
        Arc::new(SpeechGuard::default()),
    );

    let err = connector
        .list_upcoming_calendar_events(0, None, 5)
        .await
        .expect_err("OAuth exchange failure must propagate");
    let msg = format!("{err:#}");
    assert!(msg.contains("HTTP 400"), "unexpected error: {msg}");
    assert!(msg.contains("invalid_grant"), "unexpected error: {msg}");
    assert!(msg.contains("Bad refresh token"), "unexpected error: {msg}");
}

/// Routes the mock server like the real Google endpoints used by the connector:
/// `POST /token` (OAuth2 refresh exchange) and the read-only Calendar/Drive/Gmail GETs.
fn route_gws_mock(req: &RecordedRequest) -> MockHttpResponse {
    if req.method == "POST" && req.path == "/token" {
        return MockHttpResponse::json(
            200,
            r#"{"access_token": "mock-access-token", "expires_in": 3600, "token_type": "Bearer"}"#,
        );
    }

    let authorized = req.header("authorization") == Some("Bearer mock-access-token");
    if !authorized {
        return MockHttpResponse::json(401, r#"{"error": "unauthorized"}"#);
    }

    if req.method == "GET" && req.path.starts_with("/calendar/v3/calendars/primary/events") {
        let now = Utc::now();
        return MockHttpResponse::json(
            200,
            serde_json::json!({
                "items": [
                    {
                        "id": "evt_qbr",
                        "status": "confirmed",
                        "summary": "Panther Lake QBR Sync",
                        "start": { "dateTime": rfc3339(now + Duration::minutes(5)) },
                        "end": { "dateTime": rfc3339(now + Duration::minutes(65)) },
                        "attendees": [
                            { "email": "kelly@example.com", "responseStatus": "accepted" },
                            { "email": "preston@example.com", "responseStatus": "declined" },
                            { "email": "dana@example.com" }
                        ],
                        "hangoutLink": "https://meet.google.com/qbr-sync-9"
                    },
                    {
                        "id": "evt_allday",
                        "status": "confirmed",
                        "summary": "PTO",
                        "start": { "date": "2026-12-04" },
                        "end": { "date": "2026-12-05" }
                    },
                    {
                        "id": "evt_cancelled",
                        "status": "cancelled",
                        "summary": "Standup (cancelled)",
                        "start": { "dateTime": rfc3339(now + Duration::minutes(30)) },
                        "end": { "dateTime": rfc3339(now + Duration::minutes(45)) }
                    },
                    {
                        "id": "evt_zoom",
                        "status": "confirmed",
                        "summary": "Vendor Deep Dive",
                        "start": { "dateTime": rfc3339(now + Duration::minutes(120)) },
                        "end": { "dateTime": rfc3339(now + Duration::minutes(180)) },
                        "description": "Agenda attached. Join: https://zoom.us/j/987654321 pwd hunter2"
                    }
                ]
            })
            .to_string(),
        );
    }

    if req.method == "GET" && req.path.starts_with("/drive/v3/files") {
        return MockHttpResponse::json(
            200,
            serde_json::json!({
                "files": [{
                    "id": "sheet_enablement_1",
                    "name": "H1/Q3 Enablement Matrix",
                    "mimeType": "application/vnd.google-apps.spreadsheet",
                    "modifiedTime": "2026-12-01T09:00:00Z",
                    "webViewLink": "https://docs.google.com/spreadsheets/d/sheet_enablement_1"
                }]
            })
            .to_string(),
        );
    }

    // Detail route: note `encode_path_segment` percent-encodes non-alphanumerics,
    // so the message id arrives as `msg%5F42` — match any message id segment.
    if req.method == "GET" && req.path.starts_with("/gmail/v1/users/me/messages/") {
        return MockHttpResponse::json(
            200,
            serde_json::json!({
                "id": "msg_42",
                "threadId": "th_42",
                "snippet": "Preston confirmed Panther Lake server arrives Friday.",
                "internalDate": "1767000000000",
                "payload": {
                    "headers": [{ "name": "Subject", "value": "Re: Panther Lake Server Rack" }]
                }
            })
            .to_string(),
        );
    }

    if req.method == "GET" && req.path.starts_with("/gmail/v1/users/me/messages") {
        return MockHttpResponse::json(
            200,
            serde_json::json!({ "messages": [{ "id": "msg_42", "threadId": "th_42" }] })
            .to_string(),
        );
    }

    MockHttpResponse::json(404, r#"{"error": "not_found"}"#)
}
