use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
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
use zeroize::Zeroize;

#[derive(Deserialize)]
struct AuthorizedUserCredentials {
    client_id: String,
    client_secret: String,
    refresh_token: String,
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
#[derive(Default)]
pub struct LiveGwsHttpTransport {
    token_cache: RwLock<BTreeMap<PathBuf, (String, i64)>>,
}

impl LiveGwsHttpTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decrypts `~/.config/gws*/credentials.enc` directly in-process using OS Keyring
    /// (`gws-cli` entry) or `.encryption_key` file — zero subprocess calls!
    fn load_credentials(config_dir: &Path) -> Result<AuthorizedUserCredentials> {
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
        Ok(creds)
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

    async fn bearer_token(&self, config_dir: &Path) -> Result<String> {
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if let Some((tok, exp)) = self.token_cache.read().await.get(config_dir) {
            if *exp - 60 > now_s {
                return Ok(tok.clone());
            }
        }

        let mut creds = Self::load_credentials(config_dir)?;
        let client = shared_client().map_err(|e| anyhow::anyhow!("{e}"))?;
        let resp = client
            .post("https://oauth2.googleapis.com/token")
            .form(&[
                ("client_id", creds.client_id.as_str()),
                ("client_secret", creds.client_secret.as_str()),
                ("refresh_token", creds.refresh_token.as_str()),
                ("grant_type", "refresh_token"),
            ])
            .send()
            .await?
            .error_for_status()?;
        creds.client_secret.zeroize();
        creds.refresh_token.zeroize();

        let val: serde_json::Value = resp.json().await?;
        let access_token = val["access_token"]
            .as_str()
            .context("missing access_token in OAuth2 refresh")?
            .to_string();
        let expires_in = val["expires_in"].as_i64().unwrap_or(3600);
        self.token_cache
            .write()
            .await
            .insert(config_dir.to_path_buf(), (access_token.clone(), now_s + expires_in));
        Ok(access_token)
    }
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

        let resp = send_with_retry(|| {
            client
                .get(url)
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
        let dir = self.resolve_profile_dir(query.account_profile.as_deref());
        let escaped_q = q.replace('\'', "\\'");
        let mut items = Vec::new();

        // 1. Drive search for Docs & Sheets via `google-workspace` service alias `drive`.
        let drive_q = format!(
            "trashed = false and name contains '{escaped_q}' and (mimeType = 'application/vnd.google-apps.document' or mimeType = 'application/vnd.google-apps.spreadsheet')"
        );
        if let Ok(drive_val) = self
            .transport
            .get_json(
                dir,
                "drive",
                "https://www.googleapis.com/drive/v3/files",
                &[
                    ("q", drive_q),
                    ("pageSize", query.max_results.to_string()),
                    (
                        "fields",
                        "files(id,name,mimeType,modifiedTime,webViewLink)".to_string(),
                    ),
                ],
            )
            .await
        {
            if let Some(files) = drive_val["files"].as_array() {
                for f in files {
                    let id = f["id"].as_str().unwrap_or_default().to_string();
                    let name = f["name"].as_str().unwrap_or("Untitled").to_string();
                    let mime = f["mimeType"].as_str().unwrap_or("");
                    let is_sheet = mime.contains("spreadsheet");
                    let source = if is_sheet {
                        ContextSource::GoogleSheets
                    } else {
                        ContextSource::GoogleDocs
                    };
                    let link = f["webViewLink"].as_str().map(String::from).unwrap_or_else(|| {
                        if is_sheet {
                            format!("https://docs.google.com/spreadsheets/d/{id}")
                        } else {
                            format!("https://docs.google.com/document/d/{id}")
                        }
                    });
                    items.push(ContextItem {
                        id,
                        source,
                        title: name.clone(),
                        snippet: self
                            .guard
                            .sanitize_outbound(&format!("Google Workspace match: {name}")),
                        updated_at_ms: None,
                        relevance_score: 0.86,
                        open_target: OpenTarget::Url(link),
                        metadata: serde_json::json!({ "mimeType": mime }),
                    });
                }
            }
        }

        // 2. Gmail recent threads matching query (`gmail` service alias).
        if let Ok(gmail_val) = self
            .transport
            .get_json(
                dir,
                "gmail",
                "https://gmail.googleapis.com/gmail/v1/users/me/messages",
                &[
                    ("q", q.to_string()),
                    ("maxResults", "2".to_string()),
                ],
            )
            .await
        {
            if let Some(msgs) = gmail_val["messages"].as_array() {
                for m in msgs.iter().take(2) {
                    let msg_id = m["id"].as_str().unwrap_or_default();
                    if msg_id.is_empty() {
                        continue;
                    }
                    let detail_url = format!(
                        "https://gmail.googleapis.com/gmail/v1/users/me/messages/{}",
                        encode_path_segment(msg_id)
                    );
                    if let Ok(d) = self
                        .transport
                        .get_json(
                            dir,
                            "gmail",
                            &detail_url,
                            &[("format", "metadata".to_string())],
                        )
                        .await
                    {
                        let subject = d["payload"]["headers"]
                            .as_array()
                            .and_then(|hs| {
                                hs.iter().find_map(|h| {
                                    (h["name"].as_str() == Some("Subject"))
                                        .then(|| h["value"].as_str().unwrap_or_default().to_string())
                                })
                            })
                            .unwrap_or_else(|| format!("Gmail Thread {msg_id}"));
                        let raw_snip: String = d["snippet"]
                            .as_str()
                            .unwrap_or_default()
                            .chars()
                            .take(320)
                            .collect();
                        items.push(ContextItem {
                            id: msg_id.to_string(),
                            source: ContextSource::Gmail,
                            title: subject,
                            snippet: self.guard.sanitize_outbound(&raw_snip),
                            updated_at_ms: None,
                            relevance_score: 0.82,
                            open_target: OpenTarget::Url(format!(
                                "https://mail.google.com/mail/u/0/#inbox/{msg_id}"
                            )),
                            metadata: serde_json::json!({}),
                        });
                    }
                }
            }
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
