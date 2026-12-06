//! Pinned-corpus integrity verification (`REQ-EVL-01`).

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// `_corpus_index.json` written by `scripts/fetch-eval-corpus.py`.
#[derive(Clone, Debug, Deserialize)]
pub struct CorpusIndex {
    pub corpus_id: String,
    pub schema_version: u32,
    pub downloaded_bytes: u64,
    pub files: std::collections::BTreeMap<String, CorpusIndexEntry>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CorpusIndexEntry {
    pub sha256: String,
    pub origin: String,
    #[serde(default)]
    pub category: String,
}

pub struct Corpus {
    pub root: PathBuf,
    pub index: CorpusIndex,
    /// SHA-256 over the canonical (path, digest) set of every corpus file.
    pub digest: String,
}

impl Corpus {
    /// Open and fully verify the corpus at `root`: the index must exist, every
    /// recorded file must be present with a matching SHA-256, and no stray
    /// files may sit inside the corpus tree.
    pub fn open_verify(root: &Path) -> Result<Self> {
        let index_path = root.join("_corpus_index.json");
        if !index_path.is_file() {
            bail!(
                "corpus index {} missing — run `python3 scripts/fetch-eval-corpus.py` first",
                index_path.display()
            );
        }
        let raw = std::fs::read_to_string(&index_path)
            .with_context(|| format!("reading {}", index_path.display()))?;
        let index: CorpusIndex =
            serde_json::from_str(&raw).context("parsing _corpus_index.json")?;

        if index.files.is_empty() {
            bail!("corpus index declares no files");
        }

        // Verify every declared file and collect the corpus digest.
        let mut hasher = Sha256::new();
        for (rel, entry) in &index.files {
            let path = root.join(rel);
            let bytes = std::fs::read(&path)
                .with_context(|| format!("corpus file {} missing", path.display()))?;
            let digest = hex::encode(Sha256::digest(&bytes));
            if digest != entry.sha256 {
                bail!(
                    "corpus integrity failure: {} sha256 {} != pinned {}",
                    path.display(),
                    digest,
                    entry.sha256
                );
            }
            hasher.update(rel.len().to_le_bytes());
            hasher.update(rel.as_bytes());
            hasher.update(digest.as_bytes());
        }

        // Reject undeclared stray files (keeps runs reproducible).
        let mut on_disk: Vec<String> = Vec::new();
        collect_files(root, root, &mut on_disk)?;
        for rel in &on_disk {
            if !index.files.contains_key(rel) {
                bail!(
                    "undeclared file in corpus tree: {}",
                    root.join(rel).display()
                );
            }
        }

        Ok(Self {
            root: root.to_path_buf(),
            digest: hex::encode(hasher.finalize()),
            index,
        })
    }

    pub fn unit_path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    /// Total seconds of adversarial-noise audio (for `noise_hallucination_fph`).
    pub fn noise_seconds(&self) -> f64 {
        let mut secs = 0.0;
        for (rel, entry) in &self.index.files {
            if entry.category == "adversarial_noise" {
                if let Ok(dur) = wav_seconds(&self.root.join(rel)) {
                    secs += dur;
                }
            }
        }
        secs
    }
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_files(root, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .expect("prefix")
                .to_string_lossy()
                .replace('\\', "/");
            if rel != "_corpus_index.json" {
                out.push(rel);
            }
        }
    }
    Ok(())
}

fn wav_seconds(path: &Path) -> Result<f64> {
    let reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    Ok(reader.duration() as f64 / f64::from(spec.sample_rate))
}
