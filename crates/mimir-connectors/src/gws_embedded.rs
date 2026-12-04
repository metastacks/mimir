use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::{DateTime, SecondsFormat, Utc};
use google_workspace::client::{send_with_retry, shared_client};
use google_workspace::discovery::{fetch_discovery_document, RestDescription};
use google_workspace::services::resolve_service;
use google_workspace::validate::{encode_path_segment, reject_dangerous_chars};
use mimir_core::{
    ConnectorHealth, ContextConnector, ContextItem, ContextQuery, ContextSource, GuardedText,
    OpenTarget,
};
use mimir_guard::SpeechGuard;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;
use zeroize::{Zeroize, Zeroizing};

/// Google OAuth2 authorization-server token endpoint used for in-process
/// refresh-token exchanges (`REQ-CON-06`). Overridable via credentials `token_uri`
/// or [`LiveGwsHttpTransport::with_token_url`] (used by integration tests).
pub const DEFAULT_OAUTH_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// Seconds before the cached access token's expiry at which a proactive refresh happens.
const TOKEN_EXPIRY_SAFETY_MARGIN_S: i64 = 60;

/// Decrypted `~/.config/gws*/credentials.enc` authorized-user JSON payload
/// (`REQ-CON-05`, `REQ-CON-06`). Every field is heap-scrubbed with `zeroize`
/// once the OAuth2 exchange completes.
#[derive(Deserialize, Zeroize)]
struct AuthorizedUserCredentials {
    client_id: String,
    client_secret: String,
    refresh_token: String,
    /// Optional gcloud-style token URI override (defaults to [`DEFAULT_OAUTH_TOKEN_URL`]).
    #[serde(default)]
    token_uri: Option<String>,
}

/// Minimal OAuth2 token-endpoint response (`access_token` + `expires_in`), parsed
/// from raw bytes so the buffer can be `zeroize`d immediately after decoding.
#[derive(Deserialize, Zeroize)]
struct OAuthTokenResponse {
    access_token: String,
    #[serde(default = "default_expires_in_s")]
    expires_in: i64,
}

fn default_expires_in_s() -> i64 {
    3600
}

/// Pluggable HTTP/API transport used by `GoogleWorkspaceCrateConnector` so offline tests
/// and live Google APIs share the exact same `google-workspace` crate validation & discovery code.
#[async_trait]
pub trait GwsTransportBackend: Send + Sync {
    fn is_authenticated(&self, config_dir: &Path) -> bool;
    async fn get_json(
        &self,
        config_dir: &Path,
        service_alias: &str,
        url: &str,
        query_params: &[(&str, String)],
    ) -> Result<serde_json::Value>;
}

/// Live pure-Rust transport backed directly by `google_workspace::client::shared_client`
/// and `~/.config/gws*/credentials.enc` AES-256-GCM keyring decryption (`AC-027`).
///
/// Performs the full in-process OAuth2 refresh-token exchange against
/// `https://oauth2.googleapis.com/token` (reqwest + rustls, never a `gws` CLI
/// subprocess per `ADR-006`) and caches the resulting access token with its
/// expiry (`REQ-CON-06`).
#[derive(Default)]
pub struct LiveGwsHttpTransport {
    token_cache: RwLock<BTreeMap<PathBuf, (String, i64)>>,
    token_url: Option<String>,
    api_base_override: Option<String>,
}

impl LiveGwsHttpTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// Overrides the OAuth2 token endpoint (integration tests point this at a local
    /// `tokio::net::TcpListener` mock server). Production code leaves the Google default.
    pub fn with_token_url(mut self, token_url: impl Into<String>) -> Self {
        self.token_url = Some(token_url.into());
        self
    }

    /// Redirects Google API hosts (`www|gmail|docs.googleapis.com`) to a mock base URL
    /// (integration tests point this at a local `tokio::net::TcpListener` mock server).
    /// Production code leaves this unset so URLs reach the real Google endpoints.
    pub fn with_api_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.api_base_override = Some(base_url.into());
        self
    }

    /// Applies [`Self::with_api_base_url`] to a production Google API URL.
    fn rewrite_api_url(&self, url: &str) -> String {
        let Some(base) = self.api_base_override.as_deref() else {
            return url.to_string();
        };
        for host in [
            "https://www.googleapis.com",
            "https://gmail.googleapis.com",
            "https://docs.googleapis.com",
        ] {
            if let Some(rest) = url.strip_prefix(host) {
                return format!("{base}{rest}");
            }
        }
        url.to_string()
    }

    /// Resolves the effective OAuth2 token endpoint: explicit override, then the
    /// credentials' own `token_uri`, then the Google default.
    fn effective_token_url(&self, creds: &AuthorizedUserCredentials) -> String {
        self.token_url
            .clone()
            .or_else(|| creds.token_uri.clone())
            .unwrap_or_else(|| DEFAULT_OAUTH_TOKEN_URL.to_string())
    }

    /// Decrypts `~/.config/gws*/credentials.enc` directly in-process using OS Keyring
    /// (`gws-cli` entry) or `.encryption_key` file — zero subprocess calls!
    fn load_credentials(config_dir: &Path) -> Result<Zeroizing<AuthorizedUserCredentials>> {
        let enc_path = config_dir.join("credentials.enc");
        let data = std::fs::read(&enc_path)
            .with_context(|| format!("reading {}", enc_path.display()))?;
        if data.len() < 12 {
            bail!("credentials.enc too short");
        }
        let mut key = Self::load_aes_key(config_dir)?;
        let cipher = Aes256Gcm::new_from_slice(&key)
            .map_err(|e| anyhow::anyhow!("initializing AES-256-GCM cipher: {e}"))?;
        key.zeroize();

        let nonce = Nonce::from_slice(&data[..12]);
        let mut plaintext = cipher
            .decrypt(nonce, &data[12..])
            .map_err(|_| anyhow::anyhow!("decrypting gws credentials.enc failed"))?;
        let creds: AuthorizedUserCredentials = serde_json::from_slice(&plaintext)
            .context("parsing decrypted gws authorized_user JSON")?;
        plaintext.zeroize();
        Ok(Zeroizing::new(creds))
    }

    fn load_aes_key(config_dir: &Path) -> Result<[u8; 32]> {
        let username = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "unknown-user".to_string());

        if let Ok(entry) = keyring::Entry::new("gws-cli", &username) {
            if let Ok(b64) = entry.get_password() {
                if let Some(arr) = decode_32_byte_key(&b64) {
                    return Ok(arr);
                }
            }
        }

        let key_file = config_dir.join(".encryption_key");
        if let Ok(b64) = std::fs::read_to_string(&key_file) {
            if let Some(arr) = decode_32_byte_key(&b64) {
                return Ok(arr);
            }
        }
        bail!("No gws encryption key available in OS keyring or {}", key_file.display())
    }

    /// Performs the in-process OAuth2 refresh-token exchange and returns a bearer
    /// access token, caching `(token, expiry)` per config directory so repeated
    /// read-only calls reuse the same token until `expires_in - 60s`.
    async fn bearer_token(&self, config_dir: &Path) -> Result<String> {
        let now_s = unix_now_s();
        if let Some((tok, exp)) = self.token_cache.read().await.get(config_dir) {
            if *exp - TOKEN_EXPIRY_SAFETY_MARGIN_S > now_s {
                return Ok(tok.clone());
            }
        }

        let creds = Self::load_credentials(config_dir)?;
        if creds.refresh_token.trim().is_empty() {
            bail!("gws credentials.enc has an empty refresh_token; re-authenticate with `gws login`");
        }
        let token_url = self.effective_token_url(&creds);
        let client = shared_client().map_err(|e| anyhow::anyhow!("{e}"))?;
        let resp = client
            .post(&token_url)
            .form(&[
                ("client_id", creds.client_id.as_str()),
                ("client_secret", creds.client_secret.as_str()),
                ("refresh_token", creds.refresh_token.as_str()),
                ("grant_type", "refresh_token"),
            ])
            .send()
            .await?;

        let status = resp.status();
        // Read the raw body into a zeroizeable buffer so the access token never
        // lingers in a long-lived `serde_json::Value`.
        let mut raw = read_response_body(resp).await?;
        if !status.is_success() {
            let detail = bounded_oauth_error_detail(&raw);
            raw.zeroize();
            bail!("OAuth2 token exchange at {token_url} failed with HTTP {status}: {detail}");
        }
        let parsed: OAuthTokenResponse = serde_json::from_slice(&raw)
            .context("parsing OAuth2 token endpoint response")?;
        raw.zeroize();
        // `Zeroizing` scrubs the token response fields on drop.
        let token = Zeroizing::new(parsed);
        let expires_at = now_s + token.expires_in;
        let access_token = token.access_token.clone();

        // Re-check under the write lock before inserting: if a concurrent caller
        // refreshed while we were exchanging, keep its (fresher) cached token.
        let mut cache = self.token_cache.write().await;
        if let Some((tok, exp)) = cache.get(config_dir) {
            if *exp - TOKEN_EXPIRY_SAFETY_MARGIN_S > now_s {
                return Ok(tok.clone());
            }
        }
        cache.insert(config_dir.to_path_buf(), (access_token.clone(), expires_at));
        Ok(access_token)
    }

    /// Drops any cached access token for `config_dir` (forces the next call to re-exchange).
    pub async fn clear_token_cache(&self, config_dir: &Path) {
        self.token_cache.write().await.remove(config_dir);
    }
}

fn unix_now_s() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Reads a response body into a `Vec<u8>` that the caller can `zeroize`.
async fn read_response_body(resp: reqwest::Response) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut resp = resp;
    while let Some(chunk) = resp.chunk().await? {
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Extracts a bounded, secret-free error summary from an OAuth2 error body
/// (`{"error": "invalid_grant", "error_description": "..."}`).
fn bounded_oauth_error_detail(raw: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| {
            let err = v["error"].as_str().unwrap_or("unknown_error");
            let desc = v["error_description"].as_str().unwrap_or("");
            if desc.is_empty() {
                Some(err.to_string())
            } else {
                Some(format!("{err}: {desc}"))
            }
        })
        .unwrap_or_else(|| {
            String::from_utf8_lossy(raw).chars().take(180).collect()
        })
}

fn decode_32_byte_key(b64: &str) -> Option<[u8; 32]> {
    let mut decoded = B64.decode(b64.trim()).ok()?;
    if decoded.len() == 32 {
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&decoded);
        decoded.zeroize();
        Some(arr)
    } else {
        decoded.zeroize();
        None
    }
}

// ---------------------------------------------------------------------------
// Read-only Calendar / Drive / Gmail helper records (`SPEC-05` §4, `REQ-CON-06`)
// ---------------------------------------------------------------------------

/// Parsed read-only Calendar event summary used for meeting-window correlation
/// (`SPEC-03` §4). All-day events (date-only, no `dateTime`) are skipped because
/// they carry no meaningful meeting window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarEventRecord {
    /// Google Calendar event id.
    pub id: String,
    /// Event `summary` (falls back to `"(untitled)"`).
    pub title: String,
    /// Event start in epoch milliseconds.
    pub start_ms: i64,
    /// Event end in epoch milliseconds.
    pub end_ms: i64,
    /// Attendee emails with an accepted/tentative/no-response status (declined filtered).
    pub attendees: Vec<String>,
    /// Meet link / conference URI when present (`hangoutLink` or `conferenceData`).
    pub meeting_url: Option<String>,
    /// Calendar event status (`confirmed`, `tentative`, `cancelled`).
    pub status: String,
}

/// Parsed read-only Drive file record (`drive` -> `files.list`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriveFileRecord {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub modified_time: Option<String>,
    pub web_view_link: Option<String>,
}

/// Parsed read-only Gmail message record (`gmail` -> `messages.list` + `messages.get`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GmailMessageRecord {
    pub id: String,
    pub thread_id: String,
    pub subject: String,
    /// Bounded plain-text snippet as returned by the Gmail API.
    pub snippet: String,
    pub internal_date_ms: Option<i64>,
}

/// Converts epoch milliseconds to an RFC 3339 UTC timestamp (`Calendar.events.list`
/// `timeMin` parameter format).
pub fn epoch_ms_to_rfc3339(epoch_ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(epoch_ms)
        .unwrap_or(DateTime::UNIX_EPOCH)
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Parses an RFC 3339 `dateTime` from a Calendar event start/end object into epoch
/// milliseconds. Returns `None` for all-day (date-only) events and malformed values.
fn parse_calendar_datetime_ms(obj: &serde_json::Value) -> Option<i64> {
    let dt = obj["dateTime"].as_str()?;
    DateTime::parse_from_rfc3339(dt)
        .ok()
        .map(|parsed| parsed.timestamp_millis())
}

/// Extracts the best meeting URL for a Calendar event:
/// `hangoutLink` -> `conferenceData.entryPoints[video]` -> conferencing links
/// embedded in the event description (Meet / Zoom / Teams).
fn extract_meeting_url(event: &serde_json::Value) -> Option<String> {
    if let Some(link) = event["hangoutLink"].as_str() {
        if link.starts_with("https://") {
            return Some(link.to_string());
        }
    }
    if let Some(entry_points) = event["conferenceData"]["entryPoints"].as_array() {
        for ep in entry_points {
            let is_video = ep["entryPointType"].as_str() == Some("video");
            if is_video {
                if let Some(uri) = ep["uri"].as_str() {
                    if uri.starts_with("https://") {
                        return Some(uri.to_string());
                    }
                }
            }
        }
    }
    // Fall back to conferencing links pasted into the description.
    let description = event["description"].as_str().unwrap_or_default();
    description.split_whitespace().find(|tok| {
        tok.starts_with("https://")
            && (tok.contains("meet.google.com")
                || tok.contains("zoom.us/j/")
                || tok.contains("teams.microsoft.com"))
    })
    // Trim trailing punctuation that commonly trails pasted links.
    .map(|tok| tok.trim_end_matches([',', '.', ')', '>', ';']).to_string())
    .filter(|tok| !tok.is_empty())
}

/// Parses a raw `Calendar.events.list` JSON payload into [`CalendarEventRecord`]s,
/// skipping cancelled events and all-day (date-only) entries.
pub fn parse_calendar_events(events_json: &serde_json::Value) -> Vec<CalendarEventRecord> {
    let mut out = Vec::new();
    let Some(items) = events_json["items"].as_array() else {
        return out;
    };
    for item in items {
        let status = item["status"].as_str().unwrap_or("confirmed").to_string();
        if status == "cancelled" {
            continue;
        }
        let (Some(start_ms), Some(end_ms)) = (
            parse_calendar_datetime_ms(&item["start"]),
            parse_calendar_datetime_ms(&item["end"]),
        ) else {
            continue; // All-day or malformed event: no meeting window.
        };
        let attendees = item["attendees"]
            .as_array()
            .map(|list| {
                list.iter()
                    .filter(|a| {
                        a["email"].as_str().is_some()
                            && a["responseStatus"].as_str() != Some("declined")
                    })
                    .filter_map(|a| a["email"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        out.push(CalendarEventRecord {
            id: item["id"].as_str().unwrap_or_default().to_string(),
            title: item["summary"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("(untitled)")
                .to_string(),
            start_ms,
            end_ms,
            attendees,
            meeting_url: extract_meeting_url(item),
            status,
        });
    }
    out
}

/// Parses a raw `Drive.files.list` JSON payload into [`DriveFileRecord`]s.
pub fn parse_drive_files(files_json: &serde_json::Value) -> Vec<DriveFileRecord> {
    let mut out = Vec::new();
    if let Some(files) = files_json["files"].as_array() {
        for f in files {
            let id = f["id"].as_str().unwrap_or_default().to_string();
            if id.is_empty() {
                continue;
            }
            out.push(DriveFileRecord {
                id,
                name: f["name"].as_str().unwrap_or("Untitled").to_string(),
                mime_type: f["mimeType"].as_str().unwrap_or_default().to_string(),
                modified_time: f["modifiedTime"].as_str().map(String::from),
                web_view_link: f["webViewLink"].as_str().map(String::from),
            });
        }
    }
    out
}

/// Parses a raw `Gmail.messages.get` (`format=metadata`) JSON payload into a
/// [`GmailMessageRecord`].
pub fn parse_gmail_message(msg_json: &serde_json::Value) -> GmailMessageRecord {
    let subject = msg_json["payload"]["headers"]
        .as_array()
        .and_then(|hs| {
            hs.iter().find_map(|h| {
                (h["name"].as_str() == Some("Subject"))
                    .then(|| h["value"].as_str().unwrap_or_default().to_string())
            })
        })
        .unwrap_or_default();
    GmailMessageRecord {
        id: msg_json["id"].as_str().unwrap_or_default().to_string(),
        thread_id: msg_json["threadId"].as_str().unwrap_or_default().to_string(),
        subject,
        snippet: msg_json["snippet"].as_str().unwrap_or_default().to_string(),
        internal_date_ms: msg_json["internalDate"].as_str().and_then(|d| d.parse().ok()),
    }
}


#[async_trait]
impl GwsTransportBackend for LiveGwsHttpTransport {
    fn is_authenticated(&self, config_dir: &Path) -> bool {
        config_dir.join("credentials.enc").is_file()
    }

    async fn get_json(
        &self,
        config_dir: &Path,
        service_alias: &str,
        url: &str,
        query_params: &[(&str, String)],
    ) -> Result<serde_json::Value> {
        let (_api_name, _ver) =
            resolve_service(service_alias).map_err(|e| anyhow::anyhow!("{e}"))?;
        let token = self.bearer_token(config_dir).await?;
        let client = shared_client().map_err(|e| anyhow::anyhow!("{e}"))?;
        let qp: Vec<(String, String)> = query_params
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect();

        let effective_url = self.rewrite_api_url(url);
        let resp = send_with_retry(|| {
            client
                .get(&effective_url)
                .bearer_auth(&token)
                .query(&qp)
        })
        .await?
        .error_for_status()?;

        Ok(resp.json().await?)
    }
}

/// Direct in-process Google Workspace connector built on the `google-workspace` crate (`AC-027`).
pub struct GoogleWorkspaceCrateConnector {
    default_config_dir: PathBuf,
    profiles: BTreeMap<String, PathBuf>,
    discovery_cache_dir: Option<PathBuf>,
    transport: Arc<dyn GwsTransportBackend>,
    guard: Arc<SpeechGuard>,
}

impl GoogleWorkspaceCrateConnector {
    pub fn new(
        default_config_dir: PathBuf,
        profiles: BTreeMap<String, PathBuf>,
        discovery_cache_dir: Option<PathBuf>,
        transport: Arc<dyn GwsTransportBackend>,
        guard: Arc<SpeechGuard>,
    ) -> Self {
        Self {
            default_config_dir,
            profiles,
            discovery_cache_dir,
            transport,
            guard,
        }
    }

    /// Uses `google_workspace::services::resolve_service` + `fetch_discovery_document` directly.
    pub async fn inspect_service_discovery(&self, alias: &str) -> Result<RestDescription> {
        let (api_name, version) = resolve_service(alias).map_err(|e| anyhow::anyhow!("{e}"))?;
        fetch_discovery_document(&api_name, &version, self.discovery_cache_dir.as_deref()).await
    }

    fn resolve_profile_dir(&self, profile: Option<&str>) -> &Path {
        profile
            .and_then(|p| self.profiles.get(p))
            .map(PathBuf::as_path)
            .unwrap_or(&self.default_config_dir)
    }

    /// Reads multi-tab Google Docs (`includeTabsContent: true`), preferring the `Transcript` tab
    /// for `"Notes by Gemini"` meeting docs (`SPEC-05` §4).
    pub async fn fetch_doc_preferring_transcript_tab(
        &self,
        doc_id: &str,
        profile: Option<&str>,
    ) -> Result<GuardedText> {
        reject_dangerous_chars(doc_id, "documentId").map_err(|e| anyhow::anyhow!("{e}"))?;
        let dir = self.resolve_profile_dir(profile);
        let url = format!(
            "https://docs.googleapis.com/v1/documents/{}",
            encode_path_segment(doc_id)
        );
        let val = self
            .transport
            .get_json(
                dir,
                "docs",
                &url,
                &[("includeTabsContent", "true".to_string())],
            )
            .await?;

        let extracted = extract_google_doc_tab_text(&val);
        Ok(self.guard.sanitize_outbound(&extracted))
    }

    /// Read-only Calendar upcoming-events helper (`calendar` -> `events.list`,
    /// `singleEvents=true&orderBy=startTime`) validated through
    /// `google_workspace::services::resolve_service` (`SPEC-05` §4, `REQ-CON-06`).
    ///
    /// Returns confirmed timed events starting at or after `now_ms`, ordered by the
    /// API's `startTime` ordering, with attendees and Meet/conference URLs parsed for
    /// `mimir-context` meeting-window correlation (`SPEC-03` §4).
    pub async fn list_upcoming_calendar_events(
        &self,
        now_ms: i64,
        profile: Option<&str>,
        max_results: usize,
    ) -> Result<Vec<CalendarEventRecord>> {
        // Validate the `calendar` service alias in-process before touching HTTP.
        resolve_service("calendar").map_err(|e| anyhow::anyhow!("{e}"))?;
        let dir = self.resolve_profile_dir(profile);
        let time_min = epoch_ms_to_rfc3339(now_ms);
        let val = self
            .transport
            .get_json(
                dir,
                "calendar",
                "https://www.googleapis.com/calendar/v3/calendars/primary/events",
                &[
                    ("singleEvents", "true".to_string()),
                    ("orderBy", "startTime".to_string()),
                    ("timeMin", time_min),
                    ("maxResults", max_results.to_string()),
                    (
                        "fields",
                        "items(id,summary,status,start,end,attendees(email,responseStatus),hangoutLink,conferenceData(entryPoints(entryPointType,uri)),description)"
                            .to_string(),
                    ),
                ],
            )
            .await?;
        let mut records = parse_calendar_events(&val);
        records.truncate(max_results);
        Ok(records)
    }

    /// Read-only Drive files helper (`drive` -> `files.list`) validated through
    /// `resolve_service` (`SPEC-05` §4, `REQ-CON-06`).
    ///
    /// `name_contains` and `mime_types` compose a safe `q` filter (single quotes
    /// escaped; dangerous unicode rejected by `google_workspace::validate`).
    pub async fn list_drive_files(
        &self,
        profile: Option<&str>,
        name_contains: Option<&str>,
        mime_types: &[&str],
        max_results: usize,
    ) -> Result<Vec<DriveFileRecord>> {
        resolve_service("drive").map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut clauses = vec!["trashed = false".to_string()];
        if let Some(name) = name_contains.map(str::trim).filter(|n| !n.is_empty()) {
            reject_dangerous_chars(name, "driveNameQuery").map_err(|e| anyhow::anyhow!("{e}"))?;
            clauses.push(format!("name contains '{}'", name.replace('\'', "\\'")));
        }
        if !mime_types.is_empty() {
            let mimes: Vec<String> = mime_types
                .iter()
                .map(|m| format!("mimeType = '{m}'"))
                .collect();
            clauses.push(format!("({})", mimes.join(" or ")));
        }
        let dir = self.resolve_profile_dir(profile);
        let val = self
            .transport
            .get_json(
                dir,
                "drive",
                "https://www.googleapis.com/drive/v3/files",
                &[
                    ("q", clauses.join(" and ")),
                    ("pageSize", max_results.to_string()),
                    (
                        "fields",
                        "files(id,name,mimeType,modifiedTime,webViewLink)".to_string(),
                    ),
                ],
            )
            .await?;
        let mut records = parse_drive_files(&val);
        records.truncate(max_results);
        Ok(records)
    }

    /// Read-only Gmail messages helper (`gmail` -> `messages.list` +
    /// `messages.get?format=metadata`) validated through `resolve_service`
    /// (`SPEC-05` §4, `REQ-CON-06`).
    pub async fn list_gmail_messages(
        &self,
        query: &str,
        profile: Option<&str>,
        max_results: usize,
    ) -> Result<Vec<GmailMessageRecord>> {
        resolve_service("gmail").map_err(|e| anyhow::anyhow!("{e}"))?;
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        reject_dangerous_chars(q, "gmailQuery").map_err(|e| anyhow::anyhow!("{e}"))?;
        let dir = self.resolve_profile_dir(profile);
        let list = self
            .transport
            .get_json(
                dir,
                "gmail",
                "https://gmail.googleapis.com/gmail/v1/users/me/messages",
                &[("q", q.to_string()), ("maxResults", max_results.to_string())],
            )
            .await?;

        let mut records = Vec::new();
        if let Some(messages) = list["messages"].as_array() {
            for m in messages.iter().take(max_results) {
                let msg_id = m["id"].as_str().unwrap_or_default();
                if msg_id.is_empty() {
                    continue;
                }
                let detail_url = format!(
                    "https://gmail.googleapis.com/gmail/v1/users/me/messages/{}",
                    encode_path_segment(msg_id)
                );
                let detail = self
                    .transport
                    .get_json(dir, "gmail", &detail_url, &[("format", "metadata".to_string())])
                    .await?;
                records.push(parse_gmail_message(&detail));
            }
        }
        Ok(records)
    }
}

pub fn extract_google_doc_tab_text(doc_json: &serde_json::Value) -> String {
    if let Some(tabs) = doc_json["tabs"].as_array() {
        // Priority 1: "Transcript" tab; Priority 2: "Full notes" tab; Priority 3: first tab.
        let chosen = tabs
            .iter()
            .find(|t| {
                t["tabProperties"]["title"]
                    .as_str()
                    .map(|s| s.eq_ignore_ascii_case("Transcript"))
                    .unwrap_or(false)
            })
            .or_else(|| {
                tabs.iter().find(|t| {
                    t["tabProperties"]["title"]
                        .as_str()
                        .map(|s| s.eq_ignore_ascii_case("Full notes"))
                        .unwrap_or(false)
                })
            })
            .or_else(|| tabs.first());

        if let Some(tab) = chosen {
            let mut out = String::new();
            if let Some(content) = tab["documentTab"]["body"]["content"].as_array() {
                for block in content {
                    if let Some(elems) = block["paragraph"]["elements"].as_array() {
                        for el in elems {
                            if let Some(txt) = el["textRun"]["content"].as_str() {
                                out.push_str(txt);
                            }
                        }
                    }
                }
            }
            if !out.trim().is_empty() {
                return out;
            }
        }
    }

    let mut fallback = String::new();
    if let Some(content) = doc_json["body"]["content"].as_array() {
        for block in content {
            if let Some(elems) = block["paragraph"]["elements"].as_array() {
                for el in elems {
                    if let Some(txt) = el["textRun"]["content"].as_str() {
                        fallback.push_str(txt);
                    }
                }
            }
        }
    }
    fallback
}

#[async_trait]
impl ContextConnector for GoogleWorkspaceCrateConnector {
    fn id(&self) -> &str {
        "google-workspace"
    }

    fn source(&self) -> ContextSource {
        ContextSource::GoogleDocs
    }

    fn is_configured(&self) -> bool {
        self.transport.is_authenticated(&self.default_config_dir)
    }

    async fn health_check(&self) -> ConnectorHealth {
        if self.is_configured() {
            ConnectorHealth::Healthy
        } else {
            ConnectorHealth::Unconfigured
        }
    }

    async fn search(&self, query: &ContextQuery) -> Result<Vec<ContextItem>> {
        let q = query.query_text.as_str().trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        reject_dangerous_chars(q, "query").map_err(|e| anyhow::anyhow!("{e}"))?;
        let profile = query.account_profile.as_deref();
        let mut items = Vec::new();

        // 1. Drive search for Docs & Sheets via the `drive` -> `files.list` helper.
        let drive_files = self
            .list_drive_files(
                profile,
                Some(q),
                &[
                    "application/vnd.google-apps.document",
                    "application/vnd.google-apps.spreadsheet",
                ],
                query.max_results,
            )
            .await
            .unwrap_or_default();
        for f in drive_files {
            let is_sheet = f.mime_type.contains("spreadsheet");
            let source = if is_sheet {
                ContextSource::GoogleSheets
            } else {
                ContextSource::GoogleDocs
            };
            let link = f.web_view_link.clone().unwrap_or_else(|| {
                if is_sheet {
                    format!("https://docs.google.com/spreadsheets/d/{}", f.id)
                } else {
                    format!("https://docs.google.com/document/d/{}", f.id)
                }
            });
            items.push(ContextItem {
                id: f.id.clone(),
                source,
                title: f.name.clone(),
                snippet: self
                    .guard
                    .sanitize_outbound(&format!("Google Workspace match: {}", f.name)),
                updated_at_ms: None,
                relevance_score: 0.86,
                open_target: OpenTarget::Url(link),
                metadata: serde_json::json!({ "mimeType": f.mime_type }),
            });
        }

        // 2. Gmail recent threads matching query via the `gmail` -> `messages.list` helper.
        let gmail_messages = self
            .list_gmail_messages(q, profile, 2)
            .await
            .unwrap_or_default();
        for m in gmail_messages {
            let subject = if m.subject.trim().is_empty() {
                format!("Gmail Thread {}", m.id)
            } else {
                m.subject.clone()
            };
            let raw_snip: String = m.snippet.chars().take(320).collect();
            items.push(ContextItem {
                id: m.id.clone(),
                source: ContextSource::Gmail,
                title: subject,
                snippet: self.guard.sanitize_outbound(&raw_snip),
                updated_at_ms: None,
                relevance_score: 0.82,
                open_target: OpenTarget::Url(format!(
                    "https://mail.google.com/mail/u/0/#inbox/{}",
                    m.id
                )),
                metadata: serde_json::json!({}),
            });
        }

        items.truncate(query.max_results);
        Ok(items)
    }

    async fn fetch_detail(&self, item_id: &str, max_chars: usize) -> Result<GuardedText> {
        let text = self.fetch_doc_preferring_transcript_tab(item_id, None).await?;
        let bounded: String = text.as_str().chars().take(max_chars).collect();
        Ok(self.guard.sanitize_outbound(&bounded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_ms_to_rfc3339_formats_utc_seconds() {
        assert_eq!(epoch_ms_to_rfc3339(0), "1970-01-01T00:00:00Z");
        // 2026-12-04T09:00:00Z == 1793811600 epoch seconds.
        assert_eq!(epoch_ms_to_rfc3339(1_796_374_800_000), "2026-12-04T09:00:00Z");
    }

    #[test]
    fn parse_calendar_events_skips_allday_and_cancelled_and_filters_declined() {
        let val = serde_json::json!({
            "items": [
                {
                    "id": "evt_1",
                    "status": "confirmed",
                    "summary": "QBR Sync",
                    "start": { "dateTime": "2026-12-04T17:00:00Z" },
                    "end": { "dateTime": "2026-12-04T18:00:00Z" },
                    "attendees": [
                        { "email": "kelly@example.com", "responseStatus": "accepted" },
                        { "email": "gone@example.com", "responseStatus": "declined" }
                    ],
                    "hangoutLink": "https://meet.google.com/abc-defg-hij"
                },
                { "id": "evt_2", "status": "confirmed", "summary": "PTO", "start": { "date": "2026-12-04" }, "end": { "date": "2026-12-05" } },
                { "id": "evt_3", "status": "cancelled", "summary": "Dropped", "start": { "dateTime": "2026-12-04T19:00:00Z" }, "end": { "dateTime": "2026-12-04T20:00:00Z" } },
                {
                    "id": "evt_4",
                    "status": "tentative",
                    "summary": "",
                    "start": { "dateTime": "2026-12-05T10:00:00Z" },
                    "end": { "dateTime": "2026-12-05T11:00:00Z" },
                    "conferenceData": { "entryPoints": [{ "entryPointType": "video", "uri": "https://zoom.us/j/123" }] }
                }
            ]
        });
        let events = parse_calendar_events(&val);
        assert_eq!(events.len(), 2);

        assert_eq!(events[0].id, "evt_1");
        assert_eq!(events[0].title, "QBR Sync");
        assert_eq!(events[0].start_ms, 1_796_403_600_000);
        assert_eq!(events[0].end_ms, 1_796_407_200_000);
        assert_eq!(events[0].attendees, vec!["kelly@example.com".to_string()]);
        assert_eq!(events[0].status, "confirmed");
        assert_eq!(
            events[0].meeting_url.as_deref(),
            Some("https://meet.google.com/abc-defg-hij")
        );

        assert_eq!(events[1].id, "evt_4");
        assert_eq!(events[1].title, "(untitled)");
        assert_eq!(events[1].status, "tentative");
        assert_eq!(events[1].meeting_url.as_deref(), Some("https://zoom.us/j/123"));
        assert!(events[1].attendees.is_empty());
    }

    #[test]
    fn parse_drive_files_and_gmail_message_extract_fields() {
        let files = parse_drive_files(&serde_json::json!({
            "files": [
                { "id": "f1", "name": "Matrix", "mimeType": "application/vnd.google-apps.spreadsheet", "webViewLink": "https://docs.google.com/spreadsheets/d/f1" },
                { "id": "", "name": "dropped" }
            ]
        }));
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].id, "f1");
        assert_eq!(files[0].name, "Matrix");
        assert!(files[0].web_view_link.is_some());
        assert!(files[0].modified_time.is_none());

        let msg = parse_gmail_message(&serde_json::json!({
            "id": "m1",
            "threadId": "t1",
            "snippet": "snippet text",
            "internalDate": "1796374800000",
            "payload": { "headers": [{ "name": "Subject", "value": "Hello" }] }
        }));
        assert_eq!(msg.id, "m1");
        assert_eq!(msg.thread_id, "t1");
        assert_eq!(msg.subject, "Hello");
        assert_eq!(msg.snippet, "snippet text");
        assert_eq!(msg.internal_date_ms, Some(1_796_374_800_000));
    }

    #[test]
    fn oauth_token_url_resolution_prefers_override_then_credentials() {
        let transport = LiveGwsHttpTransport::new();
        let creds = |uri: Option<&str>| AuthorizedUserCredentials {
            client_id: "cid".to_string(),
            client_secret: "secret".to_string(),
            refresh_token: "refresh".to_string(),
            token_uri: uri.map(String::from),
        };
        assert_eq!(
            transport.effective_token_url(&creds(None)),
            DEFAULT_OAUTH_TOKEN_URL
        );
        assert_eq!(
            transport.effective_token_url(&creds(Some("https://alt.example/token"))),
            "https://alt.example/token"
        );
        let overridden = transport.with_token_url("http://127.0.0.1:9/token");
        assert_eq!(
            overridden.effective_token_url(&creds(Some("https://alt.example/token"))),
            "http://127.0.0.1:9/token"
        );
    }

    #[test]
    fn api_url_rewrite_only_touches_known_google_hosts() {
        let transport = LiveGwsHttpTransport::new().with_api_base_url("http://127.0.0.1:9");
        assert_eq!(
            transport.rewrite_api_url("https://www.googleapis.com/calendar/v3/events?x=1"),
            "http://127.0.0.1:9/calendar/v3/events?x=1"
        );
        assert_eq!(
            transport.rewrite_api_url("https://gmail.googleapis.com/gmail/v1/users/me/messages"),
            "http://127.0.0.1:9/gmail/v1/users/me/messages"
        );
        // Unknown hosts pass through untouched (no accidental redirect).
        assert_eq!(
            transport.rewrite_api_url("https://oauth2.googleapis.com/token"),
            "https://oauth2.googleapis.com/token"
        );
        // No override configured: production URLs untouched.
        assert_eq!(
            LiveGwsHttpTransport::new()
                .rewrite_api_url("https://www.googleapis.com/calendar/v3/events"),
            "https://www.googleapis.com/calendar/v3/events"
        );
    }

    #[test]
    fn oauth_error_detail_is_bounded_and_secret_free() {
        let detail = bounded_oauth_error_detail(
            br#"{"error": "invalid_grant", "error_description": "Token has been expired or revoked."}"#,
        );
        assert_eq!(detail, "invalid_grant: Token has been expired or revoked.");
        // Non-JSON bodies degrade to a bounded lossy string.
        let long: String = "x".repeat(500);
        let detail = bounded_oauth_error_detail(long.as_bytes());
        assert_eq!(detail.chars().count(), 180);
    }
}
