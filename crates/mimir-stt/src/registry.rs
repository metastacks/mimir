//! Local STT model artifact registry (`SPEC-02`, `REQ-STT-04`).
//!
//! [`SttModelRegistry`] knows how to materialize every local STT model Mimir
//! supports into its on-disk model cache directory:
//!
//! - **cached lookup**: an artifact that already exists on disk (single file, or
//!   a bundle directory with all required member files) is returned without any
//!   network access; a session memo remembers verified artifacts;
//! - **SHA-256 check**: pinned digests are verified with a streaming hasher
//!   (constant memory) before an artifact is promoted; a cached artifact whose
//!   digest no longer matches is self-healed by re-downloading;
//! - **atomic `.part` download helper**: downloads stream into a `<name>.part`
//!   sibling file and are renamed into place only after digest + size checks
//!   pass, so a crashed bootstrap never leaves a half-written model behind.
//!   `.tar.gz` bundle artifacts are additionally extracted into a `<name>.tmp`
//!   staging directory (stripping the archive root) before an atomic rename.
//!
//! Built-in artifacts cover `ggml-base.en.bin` for the `whisper-metal` /
//! `whisper-cpu` engines and the `parakeet-tdt-0.6b-v3-int8` ONNX bundle for
//! the `parakeet-coreml` engine.

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex as AsyncMutex;

/// On-disk layout of a model artifact once materialized.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelArtifactKind {
    /// A single model file consumed directly by the engine
    /// (e.g., `ggml-base.en.bin` for `whisper.cpp`).
    SingleFile,
    /// A `.tar.gz` archive that must be extracted into a directory consumed by
    /// the engine (e.g., the Parakeet TDT v3 ONNX bundle). The archive's root
    /// directory is stripped so the bundle lands at `models_dir/<filename>/`.
    TarGzBundle {
        /// Member files that must exist inside the extracted directory.
        required_files: Vec<String>,
    },
}

/// Specification of a downloadable local STT model artifact (`REQ-STT-04`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelArtifactSpec {
    /// Unique artifact id used for registry lookups (e.g., `whisper-base-en`).
    pub id: String,
    /// Engine id this artifact serves (e.g., `whisper-metal`, `parakeet-coreml`).
    pub engine_id: String,
    /// Final on-disk name inside the models directory: a file name for
    /// [`ModelArtifactKind::SingleFile`], a directory name for bundles.
    pub filename: String,
    /// Canonical download URL.
    pub download_url: String,
    /// Pinned SHA-256 hex digest. `None` means the upstream publisher does not
    /// provide a stable digest; integrity then relies on the approximate size
    /// guard plus on-load model validation.
    pub expected_sha256: Option<String>,
    /// Approximate artifact size in bytes (used as a truncated/garbage-download
    /// guard, tolerance ±4×).
    pub approx_bytes: u64,
    /// How the artifact materializes on disk.
    pub kind: ModelArtifactKind,
}

/// `ggml-base.en.bin` — the whisper.cpp English base model (~148 MB).
pub const WHISPER_GGML_BASE_EN_FILENAME: &str = "ggml-base.en.bin";
/// Commit-pinned Hugging Face URL (ggerganov/whisper.cpp @ `5359861c`), so the
/// pinned digest below can never drift with the moving `main` ref.
pub const WHISPER_GGML_BASE_EN_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-base.en.bin";
/// Published SHA-256 of `ggml-base.en.bin` at the pinned revision above.
pub const WHISPER_GGML_BASE_EN_SHA256: &str =
    "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002";
/// Exact byte length of `ggml-base.en.bin` (147,964,211 bytes ≈ 141 MiB).
pub const WHISPER_GGML_BASE_EN_BYTES: u64 = 147_964_211;

/// `parakeet-tdt-0.6b-v3-int8` — NVIDIA Parakeet TDT 0.6B v3, INT8 ONNX export
/// (~650 MB unpacked) consumed by `transcribe-rs`'s `ParakeetModel::load`.
pub const PARAKEET_TDT_V3_INT8_DIR: &str = "parakeet-tdt-0.6b-v3-int8";
/// Canonical `transcribe-rs` bundle URL (Handy mirror of the CC BY 4.0 export).
pub const PARAKEET_TDT_V3_INT8_URL: &str = "https://blob.handy.computer/parakeet-v3-int8.tar.gz";
/// Approximate archive/footprint size (the publisher does not pin exact sizes).
pub const PARAKEET_TDT_V3_INT8_APPROX_BYTES: u64 = 650_000_000;
/// Member files `ParakeetModel::load(model_dir, Quantization::Int8)` requires.
pub const PARAKEET_TDT_V3_INT8_REQUIRED_FILES: &[&str] = &[
    "encoder-model.int8.onnx",
    "decoder_joint-model.int8.onnx",
    "nemo128.onnx",
    "vocab.txt",
];

impl ModelArtifactSpec {
    fn whisper_base_en(engine_id: &str) -> Self {
        Self {
            id: if engine_id == "whisper-metal" {
                "whisper-base-en".to_string()
            } else {
                "whisper-base-en-cpu".to_string()
            },
            engine_id: engine_id.to_string(),
            filename: WHISPER_GGML_BASE_EN_FILENAME.to_string(),
            download_url: WHISPER_GGML_BASE_EN_URL.to_string(),
            expected_sha256: Some(WHISPER_GGML_BASE_EN_SHA256.to_string()),
            approx_bytes: WHISPER_GGML_BASE_EN_BYTES,
            kind: ModelArtifactKind::SingleFile,
        }
    }

    /// `ggml-base.en.bin` for the Metal-accelerated `whisper-metal` engine.
    pub fn whisper_base_en_metal() -> Self {
        Self::whisper_base_en("whisper-metal")
    }

    /// `ggml-base.en.bin` for the CPU `whisper-cpu` engine (same pinned artifact
    /// as the Metal build — the on-disk cache dedupes by filename).
    pub fn whisper_base_en_cpu() -> Self {
        Self::whisper_base_en("whisper-cpu")
    }

    /// The Parakeet TDT v3 INT8 ONNX bundle for the `parakeet-coreml` engine.
    ///
    /// Upstream does not publish a stable digest for the bundle archive, so
    /// `expected_sha256` is `None` by default: integrity relies on the size
    /// guard, the required-member layout check, and `transcribe-rs`'s on-load
    /// ONNX validation. Operators mirroring the archive internally can pin a
    /// digest by overwriting the field.
    pub fn parakeet_tdt_v3_int8() -> Self {
        Self {
            id: "parakeet-tdt-0.6b-v3-int8".to_string(),
            engine_id: "parakeet-coreml".to_string(),
            filename: PARAKEET_TDT_V3_INT8_DIR.to_string(),
            download_url: PARAKEET_TDT_V3_INT8_URL.to_string(),
            expected_sha256: None,
            approx_bytes: PARAKEET_TDT_V3_INT8_APPROX_BYTES,
            kind: ModelArtifactKind::TarGzBundle {
                required_files: PARAKEET_TDT_V3_INT8_REQUIRED_FILES
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            },
        }
    }
}

/// Pluggable transport for fetching model artifact bytes (`REQ-STT-04`).
///
/// The default [`ReqwestModelFetcher`] streams over HTTPS; tests inject
/// fixture-backed fetchers so the full download → verify → extract → rename
/// pipeline is exercised without network access.
#[async_trait]
pub trait ModelFetcher: Send + Sync {
    /// Stream the artifact at `url` into `dest_part` and return the byte count.
    async fn fetch_to(&self, url: &str, dest_part: &Path) -> Result<u64>;
}

/// Production HTTPS fetcher backed by `reqwest` (rustls, streaming chunks).
#[derive(Clone)]
pub struct ReqwestModelFetcher {
    client: reqwest::Client,
}

impl Default for ReqwestModelFetcher {
    fn default() -> Self {
        Self {
            client: reqwest::Client::new(),
        }
    }
}

#[async_trait]
impl ModelFetcher for ReqwestModelFetcher {
    async fn fetch_to(&self, url: &str, dest_part: &Path) -> Result<u64> {
        let mut resp = self.client.get(url).send().await?.error_for_status()?;
        let mut file = tokio::fs::File::create(dest_part).await?;
        let mut written: u64 = 0;
        while let Some(chunk) = resp.chunk().await? {
            file.write_all(&chunk).await?;
            written += chunk.len() as u64;
        }
        file.flush().await?;
        Ok(written)
    }
}

/// Registry of locally cached, SHA-256-verified STT model artifacts.
pub struct SttModelRegistry {
    specs: Vec<ModelArtifactSpec>,
    fetcher: Arc<dyn ModelFetcher>,
    /// Serializes bootstrap downloads of the same/different artifacts.
    download_lock: AsyncMutex<()>,
    /// Session memo: artifact id -> verified path (skips re-hashing).
    verified: Mutex<HashMap<String, PathBuf>>,
}

impl Default for SttModelRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SttModelRegistry {
    /// Registry with the built-in artifacts and the production HTTPS fetcher.
    pub fn new() -> Self {
        Self::with_fetcher(Arc::new(ReqwestModelFetcher::default()))
    }

    /// Registry with the built-in artifacts and a custom fetch transport.
    pub fn with_fetcher(fetcher: Arc<dyn ModelFetcher>) -> Self {
        Self {
            specs: vec![
                ModelArtifactSpec::whisper_base_en_metal(),
                ModelArtifactSpec::whisper_base_en_cpu(),
                ModelArtifactSpec::parakeet_tdt_v3_int8(),
            ],
            fetcher,
            download_lock: AsyncMutex::new(()),
            verified: Mutex::new(HashMap::new()),
        }
    }

    /// Registers (or replaces) an artifact spec, e.g., a pinned internal mirror.
    pub fn register(&mut self, spec: ModelArtifactSpec) {
        match self.specs.iter().position(|s| s.id == spec.id) {
            Some(idx) => self.specs[idx] = spec,
            None => self.specs.push(spec),
        }
    }

    /// All registered artifact specs.
    pub fn specs(&self) -> &[ModelArtifactSpec] {
        &self.specs
    }

    /// Look up a spec by artifact id.
    pub fn spec(&self, id: &str) -> Option<&ModelArtifactSpec> {
        self.specs.iter().find(|s| s.id == id)
    }

    /// Look up the spec serving a given engine id (`whisper-metal`,
    /// `whisper-cpu`, `parakeet-coreml`).
    pub fn spec_for_engine(&self, engine_id: &str) -> Option<&ModelArtifactSpec> {
        self.specs.iter().find(|s| s.engine_id == engine_id)
    }

    /// Returns the artifact path if it is already fully materialized on disk
    /// (file present for single-file specs; directory with every required
    /// member for bundle specs). Performs no network access and no hashing.
    pub fn resolve_cached(&self, spec: &ModelArtifactSpec, models_dir: &Path) -> Option<PathBuf> {
        let final_path = models_dir.join(&spec.filename);
        match &spec.kind {
            ModelArtifactKind::SingleFile => final_path.is_file().then_some(final_path),
            ModelArtifactKind::TarGzBundle { required_files } => {
                if !final_path.is_dir() {
                    return None;
                }
                required_files
                    .iter()
                    .all(|f| final_path.join(f).is_file())
                    .then_some(final_path)
            }
        }
    }

    /// Ensures the artifact for `id` is materialized in `models_dir`, returning
    /// its path. Uses the on-disk cache and session memo when possible, and
    /// otherwise downloads atomically (`.part` → verify → rename).
    pub async fn ensure_model(&self, id: &str, models_dir: &Path) -> Result<PathBuf> {
        let spec = self
            .spec(id)
            .with_context(|| format!("unknown STT model artifact id `{id}`"))?
            .clone();
        self.ensure_spec(&spec, models_dir).await
    }

    /// Ensures the artifact serving `engine_id` is materialized in `models_dir`.
    pub async fn ensure_model_for_engine(
        &self,
        engine_id: &str,
        models_dir: &Path,
    ) -> Result<PathBuf> {
        let spec = self
            .spec_for_engine(engine_id)
            .with_context(|| format!("no STT model artifact registered for engine `{engine_id}`"))?
            .clone();
        self.ensure_spec(&spec, models_dir).await
    }

    /// Verifies the SHA-256 digest of the file at `path` against `spec`
    /// (single-file artifacts; streamed, constant memory).
    pub fn verify_artifact(&self, path: &Path, spec: &ModelArtifactSpec) -> Result<()> {
        let Some(expected) = spec.expected_sha256.as_deref() else {
            return Ok(());
        };
        let digest = sha256_file(path)?;
        if !digest.eq_ignore_ascii_case(expected.trim()) {
            bail!(
                "model artifact {} failed SHA-256 verification: expected {}, got {}",
                path.display(),
                expected,
                digest
            );
        }
        Ok(())
    }

    async fn ensure_spec(&self, spec: &ModelArtifactSpec, models_dir: &Path) -> Result<PathBuf> {
        // Session memo: verified earlier in this process and still on disk.
        if let Some(path) = self.memoized(&spec.id) {
            if path.exists() {
                return Ok(path);
            }
        }

        // On-disk cache.
        if let Some(cached) = self.resolve_cached(spec, models_dir) {
            match self.check_cached(&cached, spec) {
                Ok(()) => {
                    self.memoize(spec.id.to_string(), cached.clone());
                    return Ok(cached);
                }
                Err(e) => {
                    tracing::warn!(
                        "cached STT model `{}` failed verification ({e:#}); re-downloading",
                        spec.id
                    );
                    let _ = std::fs::remove_file(&cached);
                }
            }
        }

        // Download. Serialize bootstraps so concurrent callers never interleave
        // writes into the same `.part` file.
        let _guard = self.download_lock.lock().await;
        // Re-check the cache once the lock is held (another waiter may have won).
        if let Some(cached) = self.resolve_cached(spec, models_dir) {
            if self.check_cached(&cached, spec).is_ok() {
                self.memoize(spec.id.to_string(), cached.clone());
                return Ok(cached);
            }
        }
        let path = self.download_spec_atomic(spec, models_dir).await?;
        self.memoize(spec.id.to_string(), path.clone());
        Ok(path)
    }

    /// Always downloads `spec` into `models_dir` atomically:
    /// stream to `<filename>.part` → digest + size verification → rename into
    /// place. Bundle artifacts are extracted into `<filename>.tmp/` (archive
    /// root stripped) before the final atomic rename. Callers are responsible
    /// for serializing concurrent downloads of the same artifact.
    pub async fn download_spec_atomic(
        &self,
        spec: &ModelArtifactSpec,
        models_dir: &Path,
    ) -> Result<PathBuf> {
        tokio::fs::create_dir_all(models_dir).await?;
        let final_path = models_dir.join(&spec.filename);

        match &spec.kind {
            ModelArtifactKind::SingleFile => {
                let part = models_dir.join(format!("{}.part", spec.filename));
                let written = self
                    .fetcher
                    .fetch_to(&spec.download_url, &part)
                    .await
                    .with_context(|| format!("downloading STT model `{}`", spec.id))?;
                if let Err(e) = self.check_downloaded(&part, written, spec) {
                    let _ = tokio::fs::remove_file(&part).await;
                    return Err(e);
                }
                tokio::fs::rename(&part, &final_path)
                    .await
                    .with_context(|| format!("promoting {}", final_path.display()))?;
            }
            ModelArtifactKind::TarGzBundle { required_files } => {
                let part = models_dir.join(format!("{}.tar.gz.part", spec.filename));
                let written = self
                    .fetcher
                    .fetch_to(&spec.download_url, &part)
                    .await
                    .with_context(|| format!("downloading STT model `{}`", spec.id))?;
                if let Err(e) = self.check_downloaded(&part, written, spec) {
                    let _ = tokio::fs::remove_file(&part).await;
                    return Err(e);
                }

                // Extract into a staging directory, stripping the archive root.
                let staging = models_dir.join(format!("{}.tmp", spec.filename));
                let _ = std::fs::remove_dir_all(&staging);
                std::fs::create_dir_all(&staging)
                    .with_context(|| format!("creating staging dir {}", staging.display()))?;
                let extracted = extract_tgz_strip_root(&part, &staging)
                    .with_context(|| format!("extracting {}", part.display()))?;
                if extracted == 0 {
                    let _ = std::fs::remove_dir_all(&staging);
                    let _ = std::fs::remove_file(&part);
                    bail!("model archive {} contained no files", part.display());
                }
                for member in required_files {
                    if !staging.join(member).is_file() {
                        let _ = std::fs::remove_dir_all(&staging);
                        let _ = std::fs::remove_file(&part);
                        bail!(
                            "model archive {} is missing required member `{member}`",
                            part.display()
                        );
                    }
                }

                // Atomically promote the staging directory (replacing any
                // leftover incomplete directory from a previous crash).
                let _ = std::fs::remove_dir_all(&final_path);
                std::fs::rename(&staging, &final_path)
                    .with_context(|| format!("promoting {}", final_path.display()))?;
                let _ = std::fs::remove_file(&part);
            }
        }

        tracing::info!(
            "STT model `{}` materialized at {}",
            spec.id,
            final_path.display()
        );
        Ok(final_path)
    }

    fn check_downloaded(&self, part: &Path, written: u64, spec: &ModelArtifactSpec) -> Result<()> {
        if spec.approx_bytes > 0 {
            let (lo, hi) = (spec.approx_bytes / 4, spec.approx_bytes.saturating_mul(4));
            if written < lo || written > hi {
                bail!(
                    "downloaded {} bytes for `{}` but expected roughly {} (bounds {lo}..={hi}); \
                     rejecting as truncated or corrupt",
                    written,
                    spec.id,
                    spec.approx_bytes
                );
            }
        }
        self.verify_artifact(part, spec)
    }

    fn check_cached(&self, cached: &Path, spec: &ModelArtifactSpec) -> Result<()> {
        match &spec.kind {
            ModelArtifactKind::SingleFile => self.verify_artifact(cached, spec),
            ModelArtifactKind::TarGzBundle { required_files } => {
                // The pinned digest (if any) covers the *archive*, which is no
                // longer present after extraction; validate layout + size.
                let total: u64 = required_files
                    .iter()
                    .filter_map(|f| std::fs::metadata(cached.join(f)).ok())
                    .map(|m| m.len())
                    .sum();
                if spec.approx_bytes > 0 && total * 8 < spec.approx_bytes {
                    bail!(
                        "extracted bundle weighs only {total} bytes (expected roughly {})",
                        spec.approx_bytes
                    );
                }
                Ok(())
            }
        }
    }

    fn memoized(&self, id: &str) -> Option<PathBuf> {
        self.verified
            .lock()
            .expect("registry memo lock poisoned")
            .get(id)
            .cloned()
    }

    fn memoize(&self, id: String, path: PathBuf) {
        self.verified
            .lock()
            .expect("registry memo lock poisoned")
            .insert(id, path);
    }
}

/// Streaming SHA-256 of a file (constant memory — never loads models into RAM).
fn sha256_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("opening {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 65_536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Extracts a `.tar.gz` archive into `dest`, stripping the archive's root
/// directory component so bundle members land directly under `dest/`.
/// Rejects any entry that tries to escape `dest` via `..` components.
fn extract_tgz_strip_root(archive: &Path, dest: &Path) -> Result<usize> {
    let file = std::fs::File::open(archive)
        .with_context(|| format!("opening archive {}", archive.display()))?;
    let gz = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(gz);
    tar.set_overwrite(true);
    let mut extracted = 0usize;
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_path_buf();
        let mut components = path
            .components()
            .filter(|c| !matches!(c, Component::CurDir));
        // First component is the archive root directory: strip it.
        if components.next().is_none() {
            continue;
        }
        let rel: PathBuf = components.collect();
        if rel.as_os_str().is_empty() {
            continue; // The root directory entry itself.
        }
        if rel
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            bail!("unsafe path in model archive: {}", path.display());
        }
        let target = dest.join(&rel);
        if entry.header().entry_type().is_dir() {
            std::fs::create_dir_all(&target)
                .with_context(|| format!("creating dir {}", target.display()))?;
        } else if entry.header().entry_type().is_file() {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            entry
                .unpack(&target)
                .with_context(|| format!("unpacking {}", target.display()))?;
            extracted += 1;
        }
        // Non-regular, non-dir entries (symlinks, devices) are skipped.
    }
    Ok(extracted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::tempdir;

    fn sha256_hex(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    /// Fetcher that always fails — proves a code path never touches the network.
    struct FailingFetcher;

    #[async_trait]
    impl ModelFetcher for FailingFetcher {
        async fn fetch_to(&self, url: &str, _dest_part: &Path) -> Result<u64> {
            bail!("FailingFetcher must never be called (url: {url})")
        }
    }

    /// Fetcher serving local fixture files mapped by URL.
    struct FixtureFetcher {
        fixtures: HashMap<String, PathBuf>,
    }

    #[async_trait]
    impl ModelFetcher for FixtureFetcher {
        async fn fetch_to(&self, url: &str, dest_part: &Path) -> Result<u64> {
            let src = self
                .fixtures
                .get(url)
                .with_context(|| format!("no fixture registered for {url}"))?;
            let bytes = std::fs::read(src)?;
            tokio::fs::write(dest_part, &bytes).await?;
            Ok(bytes.len() as u64)
        }
    }

    fn fixture_spec(filename: &str, url: &str, sha: Option<String>, approx: u64) -> ModelArtifactSpec {
        ModelArtifactSpec {
            id: filename.to_string(),
            engine_id: "fixture-engine".to_string(),
            filename: filename.to_string(),
            download_url: url.to_string(),
            expected_sha256: sha,
            approx_bytes: approx,
            kind: ModelArtifactKind::SingleFile,
        }
    }

    fn registry_with(specs: Vec<ModelArtifactSpec>, fetcher: Arc<dyn ModelFetcher>) -> SttModelRegistry {
        let mut reg = SttModelRegistry::with_fetcher(fetcher);
        for s in specs {
            reg.register(s);
        }
        reg
    }

    #[test]
    fn builtin_specs_cover_all_supported_engines_with_pinned_digests() {
        let reg = SttModelRegistry::new();

        let metal = reg.spec_for_engine("whisper-metal").expect("whisper-metal spec");
        assert_eq!(metal.filename, "ggml-base.en.bin");
        assert_eq!(metal.engine_id, "whisper-metal");
        assert_eq!(metal.download_url, WHISPER_GGML_BASE_EN_URL);
        assert!(metal.download_url.contains("/resolve/5359861c"), "URL must be commit-pinned");
        assert_eq!(metal.approx_bytes, 147_964_211);
        assert_eq!(metal.expected_sha256.as_deref(), Some(WHISPER_GGML_BASE_EN_SHA256));
        assert_eq!(WHISPER_GGML_BASE_EN_SHA256.len(), 64);

        // The CPU engine shares the same pinned ggml artifact (cache dedupes by filename).
        let cpu = reg.spec_for_engine("whisper-cpu").expect("whisper-cpu spec");
        assert_eq!(cpu.filename, metal.filename);
        assert_eq!(cpu.expected_sha256, metal.expected_sha256);
        assert_ne!(cpu.id, metal.id);

        let parakeet = reg
            .spec_for_engine("parakeet-coreml")
            .expect("parakeet-coreml spec");
        assert_eq!(parakeet.filename, "parakeet-tdt-0.6b-v3-int8");
        assert_eq!(parakeet.download_url, PARAKEET_TDT_V3_INT8_URL);
        assert!(parakeet.approx_bytes > 500_000_000);
        let ModelArtifactKind::TarGzBundle { required_files } = &parakeet.kind else {
            panic!("parakeet must be a tar.gz bundle");
        };
        assert_eq!(
            required_files,
            &PARAKEET_TDT_V3_INT8_REQUIRED_FILES
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        );

        assert!(reg.spec_for_engine("nonexistent-engine").is_none());
        assert!(reg.spec("whisper-base-en").is_some());
        assert!(reg.spec("parakeet-tdt-0.6b-v3-int8").is_some());
        assert!(reg.spec("nope").is_none());
    }

    #[tokio::test]
    async fn cached_single_file_short_circuits_without_network() {
        let dir = tempdir().unwrap();
        let models = dir.path();
        let bytes = vec![0xABu8; 8192];
        std::fs::write(models.join("cached-model.bin"), &bytes).unwrap();

        let spec = fixture_spec(
            "cached-model.bin",
            "test://never-fetched",
            Some(sha256_hex(&bytes)),
            8192,
        );
        let reg = registry_with(vec![spec], Arc::new(FailingFetcher));

        let path = reg.ensure_model("cached-model.bin", models).await.unwrap();
        assert_eq!(path, models.join("cached-model.bin"));
        assert!(!models.join("cached-model.bin.part").exists());
    }

    #[tokio::test]
    async fn corrupt_cached_file_self_heals_via_redownload() {
        let dir = tempdir().unwrap();
        let models = dir.path();
        let good = vec![0x42u8; 4096];
        let fixture = dir.path().join("good-bytes.bin");
        std::fs::write(&fixture, &good).unwrap();

        // Cache holds the wrong bytes for the pinned digest.
        std::fs::write(models.join("model.bin"), vec![0u8; 4096]).unwrap();

        let spec = fixture_spec(
            "model.bin",
            "test://model",
            Some(sha256_hex(&good)),
            4096,
        );
        let mut fixtures = HashMap::new();
        fixtures.insert("test://model".to_string(), fixture);
        let reg = registry_with(vec![spec], Arc::new(FixtureFetcher { fixtures }));

        let path = reg.ensure_model("model.bin", models).await.unwrap();
        assert_eq!(path, models.join("model.bin"));
        assert_eq!(std::fs::read(&path).unwrap(), good, "corrupt cache must be replaced");
        assert!(!models.join("model.bin.part").exists(), "no .part residue");
    }

    #[tokio::test]
    async fn single_file_download_is_atomic_and_digest_verified() {
        let dir = tempdir().unwrap();
        let models = dir.path().join("models");
        let good = vec![0x11u8; 2048];
        let fixture = dir.path().join("fixture.bin");
        std::fs::write(&fixture, &good).unwrap();

        let spec = fixture_spec("fresh.bin", "test://fresh", Some(sha256_hex(&good)), 2048);
        let mut fixtures = HashMap::new();
        fixtures.insert("test://fresh".to_string(), fixture);
        let reg = registry_with(vec![spec], Arc::new(FixtureFetcher { fixtures }));

        let path = reg
            .ensure_model("fresh.bin", &models)
            .await
            .unwrap();
        assert_eq!(path, models.join("fresh.bin"));
        assert_eq!(std::fs::read(&path).unwrap(), good);
        assert!(!models.join("fresh.bin.part").exists(), "no .part residue");

        // A second ensure hits the session memo without any fetch.
        let again = reg.ensure_model("fresh.bin", &models).await.unwrap();
        assert_eq!(again, path);
    }

    #[tokio::test]
    async fn digest_mismatch_download_is_rejected_and_cleaned_up() {
        let dir = tempdir().unwrap();
        let models = dir.path().join("models");
        let wrong_bytes = vec![0x99u8; 1024];
        let fixture = dir.path().join("wrong.bin");
        std::fs::write(&fixture, &wrong_bytes).unwrap();

        let spec = fixture_spec(
            "pinned.bin",
            "test://pinned",
            Some(sha256_hex(&[0u8; 1024])), // pinned digest of different bytes
            1024,
        );
        let mut fixtures = HashMap::new();
        fixtures.insert("test://pinned".to_string(), fixture);
        let reg = registry_with(vec![spec], Arc::new(FixtureFetcher { fixtures }));

        let err = reg.ensure_model("pinned.bin", &models).await.unwrap_err();
        assert!(err.to_string().contains("SHA-256"), "err: {err:#}");
        assert!(!models.join("pinned.bin").exists(), "rejected download must not be promoted");
        assert!(
            !models.join("pinned.bin.part").exists(),
            "rejected download must not leave .part residue"
        );
    }

    #[tokio::test]
    async fn truncated_download_rejected_by_size_guard_for_unpinned_specs() {
        let dir = tempdir().unwrap();
        let models = dir.path().join("models");
        let tiny = vec![0u8; 64];
        let fixture = dir.path().join("tiny.bin");
        std::fs::write(&fixture, &tiny).unwrap();

        // No pinned digest -> integrity relies on the size guard.
        let spec = fixture_spec("unpinned.bin", "test://unpinned", None, 1_000_000);
        let mut fixtures = HashMap::new();
        fixtures.insert("test://unpinned".to_string(), fixture);
        let reg = registry_with(vec![spec], Arc::new(FixtureFetcher { fixtures }));

        let err = reg.ensure_model("unpinned.bin", &models).await.unwrap_err();
        assert!(err.to_string().contains("truncated"), "err: {err:#}");
        assert!(!models.join("unpinned.bin").exists());
        assert!(!models.join("unpinned.bin.part").exists());
    }

    /// Builds an in-memory-style `.tar.gz` fixture on disk with a root directory
    /// `root_name/` containing the given member files.
    fn write_bundle_fixture(
        path: &Path,
        root_name: &str,
        members: &[(&str, &[u8])],
    ) -> Vec<u8> {
        let file = std::fs::File::create(path).unwrap();
        let gz = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut tar = tar::Builder::new(gz);
        let mut header = tar::Header::new_gnu();
        for (name, data) in members {
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, format!("{root_name}/{name}"), *data)
                .unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        std::fs::read(path).unwrap()
    }

    fn bundle_spec(filename: &str, url: &str, sha: Option<String>, approx: u64) -> ModelArtifactSpec {
        ModelArtifactSpec {
            id: filename.to_string(),
            engine_id: "fixture-engine".to_string(),
            filename: filename.to_string(),
            download_url: url.to_string(),
            expected_sha256: sha,
            approx_bytes: approx,
            kind: ModelArtifactKind::TarGzBundle {
                required_files: PARAKEET_TDT_V3_INT8_REQUIRED_FILES
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            },
        }
    }

    #[tokio::test]
    async fn bundle_download_extracts_members_stripping_archive_root() {
        let dir = tempdir().unwrap();
        let models = dir.path().join("models");
        let archive_path = dir.path().join("bundle.tar.gz");
        let archive_bytes = write_bundle_fixture(
            &archive_path,
            "parakeet-tdt-0.6b-v3-int8", // archive root name matches the spec filename
            &[
                ("encoder-model.int8.onnx", &[1u8; 64]),
                ("decoder_joint-model.int8.onnx", &[2u8; 64]),
                ("nemo128.onnx", &[3u8; 32]),
                ("vocab.txt", b"<blk>\nhello\nworld\n"),
            ],
        );

        let spec = bundle_spec(
            "parakeet-tdt-0.6b-v3-int8",
            "test://bundle",
            Some(sha256_hex(&archive_bytes)),
            archive_bytes.len() as u64,
        );
        let mut fixtures = HashMap::new();
        fixtures.insert("test://bundle".to_string(), archive_path);
        let reg = registry_with(vec![spec], Arc::new(FixtureFetcher { fixtures }));

        let path = reg
            .ensure_model("parakeet-tdt-0.6b-v3-int8", &models)
            .await
            .unwrap();
        assert_eq!(path, models.join("parakeet-tdt-0.6b-v3-int8"));
        for member in PARAKEET_TDT_V3_INT8_REQUIRED_FILES {
            assert!(path.join(member).is_file(), "member {member} must exist");
        }
        assert_eq!(
            std::fs::read(path.join("vocab.txt")).unwrap(),
            b"<blk>\nhello\nworld\n".to_vec()
        );
        // No residue: the downloaded archive and staging dir are cleaned up.
        assert!(!models.join("parakeet-tdt-0.6b-v3-int8.tar.gz.part").exists());
        assert!(!models.join("parakeet-tdt-0.6b-v3-int8.tmp").exists());
    }

    #[tokio::test]
    async fn bundle_cache_requires_every_member_and_survives_offline() {
        let dir = tempdir().unwrap();
        let models = dir.path();

        // Incomplete extracted bundle (missing a member) must not count as cached.
        let bundle_dir = models.join("parakeet-tdt-0.6b-v3-int8");
        std::fs::create_dir_all(&bundle_dir).unwrap();
        std::fs::write(bundle_dir.join("encoder-model.int8.onnx"), [1u8; 64]).unwrap();
        std::fs::write(bundle_dir.join("vocab.txt"), b"<blk>\n").unwrap();
        let spec = bundle_spec("parakeet-tdt-0.6b-v3-int8", "test://bundle", None, 0);
        let reg = registry_with(vec![spec.clone()], Arc::new(FailingFetcher));
        assert!(
            reg.resolve_cached(&spec, models).is_none(),
            "incomplete bundle must not resolve as cached"
        );

        // Complete the bundle: now it resolves without any network access.
        std::fs::write(bundle_dir.join("decoder_joint-model.int8.onnx"), [2u8; 64]).unwrap();
        std::fs::write(bundle_dir.join("nemo128.onnx"), [3u8; 32]).unwrap();
        assert!(reg.resolve_cached(&spec, models).is_some());
        let path = reg
            .ensure_model("parakeet-tdt-0.6b-v3-int8", models)
            .await
            .unwrap();
        assert_eq!(path, bundle_dir);
    }

    #[tokio::test]
    async fn session_memo_skips_refetch_and_rehash_within_process() {
        let dir = tempdir().unwrap();
        let models = dir.path().join("models");
        let good = vec![0x55u8; 512];
        let fixture = dir.path().join("memo.bin");
        std::fs::write(&fixture, &good).unwrap();

        let spec = fixture_spec("memo.bin", "test://memo", Some(sha256_hex(&good)), 512);
        let mut fixtures = HashMap::new();
        fixtures.insert("test://memo".to_string(), fixture);
        let reg = registry_with(vec![spec], Arc::new(FixtureFetcher { fixtures }));

        let first = reg.ensure_model("memo.bin", &models).await.unwrap();
        assert_eq!(std::fs::read(&first).unwrap(), good);

        // Corrupt the file on disk: within the session the memoized,
        // already-verified path is still returned without re-hashing or fetching.
        std::fs::write(&first, vec![0u8; 512]).unwrap();
        let second = reg
            .ensure_model("memo.bin", &models)
            .await
            .unwrap();
        assert_eq!(first, second);
    }

    #[tokio::test]
    async fn verify_artifact_enforces_pinned_digest() {
        let dir = tempdir().unwrap();
        let bytes = vec![0x77u8; 256];
        let path = dir.path().join("v.bin");
        std::fs::write(&path, &bytes).unwrap();

        let ok_spec = fixture_spec("v.bin", "test://v", Some(sha256_hex(&bytes)), 256);
        let reg = SttModelRegistry::new();
        assert!(reg.verify_artifact(&path, &ok_spec).is_ok());

        let bad_spec = fixture_spec(
            "v.bin",
            "test://v",
            Some("0000000000000000000000000000000000000000000000000000000000000000".to_string()),
            256,
        );
        let err = reg.verify_artifact(&path, &bad_spec).unwrap_err();
        assert!(err.to_string().contains("SHA-256"));
    }

    #[tokio::test]
    async fn ensure_model_for_engine_resolves_and_unknown_ids_error() {
        let dir = tempdir().unwrap();
        let models = dir.path().join("models");
        let reg = SttModelRegistry::with_fetcher(Arc::new(FailingFetcher));

        let err = reg
            .ensure_model("does-not-exist", &models)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown STT model artifact"));

        let err = reg
            .ensure_model_for_engine("does-not-exist", &models)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no STT model artifact registered for engine"));
    }

    #[tokio::test]
    async fn production_fetcher_reports_transport_errors() {
        // Unroutable loopback address: fails fast without external network use.
        let fetcher = ReqwestModelFetcher::default();
        let dest = std::env::temp_dir().join("mimir-registry-never.part");
        let res = fetcher.fetch_to("http://127.0.0.1:1/model.bin", &dest).await;
        assert!(res.is_err(), "connection to 127.0.0.1:1 must fail");
    }
}
