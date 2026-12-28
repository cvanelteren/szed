use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use chrono::Utc;

use crate::model::{
    ClaimEntry, ClaimEvidenceLedger, HumanReview, HumanStatus, ReviewSidecarFile, SCHEMA_VERSION,
};
use crate::validate::{LedgerValidation, validate_ledger};

pub const LEDGER_FILENAME: &str = "claim_evidence.json";
pub const DISCOVERY_MAX_DEPTH: usize = 3;
const SKIPPED_DIRS: &[&str] = &[".git", "target", "node_modules"];

#[derive(Debug, Clone)]
pub struct LoadedLedger {
    pub ledger_path: PathBuf,
    pub paper_dir: PathBuf,
    pub sidecar_path: PathBuf,
    pub ledger: ClaimEvidenceLedger,
    pub sidecar: ReviewSidecarFile,
    pub validation: LedgerValidation,
}

impl LoadedLedger {
    pub fn effective_review(&self, claim: &ClaimEntry) -> HumanReview {
        self.sidecar
            .reviews
            .get(&claim.claim_id)
            .cloned()
            .unwrap_or_else(|| claim.human_review.clone())
    }

    pub fn resolve_manuscript_path(&self, manuscript_file: &str) -> PathBuf {
        let candidate = Path::new(manuscript_file);
        if candidate.is_absolute() {
            return candidate.to_path_buf();
        }
        let direct = self.paper_dir.join(candidate);
        if direct.exists() {
            return direct;
        }
        let root_str = self.ledger.manuscript_root.trim();
        if !root_str.is_empty() {
            let root_path = Path::new(root_str);
            let rooted = if root_path.is_absolute() {
                root_path.join(candidate)
            } else {
                self.paper_dir.join(root_path).join(candidate)
            };
            if rooted.exists() {
                return rooted;
            }
        }
        direct
    }

    pub fn display_label(&self) -> String {
        if !self.ledger.paper_id.trim().is_empty() {
            self.ledger.paper_id.clone()
        } else {
            self.paper_dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("paper")
                .to_string()
        }
    }
}

pub fn reviews_sidecar_path(ledger_path: &Path) -> PathBuf {
    let file_name = ledger_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(LEDGER_FILENAME);
    let stem = file_name.strip_suffix(".json").unwrap_or(file_name);
    ledger_path.with_file_name(format!("{stem}.reviews.json"))
}

pub fn discover_ledgers(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = BTreeSet::new();
    for root in roots {
        if root.is_dir() {
            scan_directory(root, 0, &mut found);
        } else if root.is_file()
            && root.file_name().and_then(|name| name.to_str()) == Some(LEDGER_FILENAME)
        {
            found.insert(root.clone());
        }
    }
    found.into_iter().collect()
}

fn scan_directory(dir: &Path, depth: usize, found: &mut BTreeSet<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_file() {
            if entry.file_name().to_str() == Some(LEDGER_FILENAME) {
                found.insert(path);
            }
        } else if file_type.is_dir() && depth < DISCOVERY_MAX_DEPTH {
            let dir_name = entry.file_name();
            if let Some(name) = dir_name.to_str()
                && SKIPPED_DIRS.contains(&name)
            {
                continue;
            }
            scan_directory(&path, depth + 1, found);
        }
    }
}

pub fn load_sidecar_file(ledger_path: &Path) -> Result<ReviewSidecarFile> {
    let sidecar_path = reviews_sidecar_path(ledger_path);
    if !sidecar_path.is_file() {
        return Ok(ReviewSidecarFile::default());
    }
    let raw = fs::read_to_string(&sidecar_path)
        .with_context(|| format!("reading sidecar reviews from {}", sidecar_path.display()))?;
    let parsed: ReviewSidecarFile = serde_json::from_str(&raw)
        .with_context(|| format!("parsing sidecar reviews from {}", sidecar_path.display()))?;
    Ok(parsed)
}

pub fn load_ledger(ledger_path: &Path) -> Result<LoadedLedger> {
    let raw = fs::read_to_string(ledger_path)
        .with_context(|| format!("reading ledger {}", ledger_path.display()))?;
    let ledger: ClaimEvidenceLedger = serde_json::from_str(&raw)
        .with_context(|| format!("parsing ledger {}", ledger_path.display()))?;
    let sidecar_path = reviews_sidecar_path(ledger_path);
    let sidecar = match load_sidecar_file(ledger_path) {
        Ok(sidecar) => sidecar,
        Err(error) => {
            log::warn!(
                "evidence_review: failed to parse sidecar {}: {error:#}",
                sidecar_path.display()
            );
            ReviewSidecarFile::default()
        }
    };
    let validation = validate_ledger(&ledger);
    let paper_dir = ledger_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    Ok(LoadedLedger {
        ledger_path: ledger_path.to_path_buf(),
        paper_dir,
        sidecar_path,
        ledger,
        sidecar,
        validation,
    })
}

pub fn discover_and_load_ledgers(roots: &[PathBuf]) -> (Vec<LoadedLedger>, Vec<(PathBuf, String)>) {
    let paths = discover_ledgers(roots);
    let mut ledgers = Vec::new();
    let mut errors = Vec::new();
    for path in paths {
        match load_ledger(&path) {
            Ok(loaded) => ledgers.push(loaded),
            Err(error) => errors.push((path, format!("{error:#}"))),
        }
    }
    (ledgers, errors)
}

pub fn save_review_decision(
    ledger_path: &Path,
    paper_id: &str,
    claim_id: &str,
    status: HumanStatus,
    note: Option<&str>,
) -> Result<(HumanReview, ReviewSidecarFile)> {
    let sidecar_path = reviews_sidecar_path(ledger_path);
    let mut sidecar = if sidecar_path.is_file() {
        match load_sidecar_file(ledger_path) {
            Ok(existing) => existing,
            Err(error) => {
                log::warn!(
                    "evidence_review: overwriting unreadable sidecar {}: {error:#}",
                    sidecar_path.display()
                );
                ReviewSidecarFile::default()
            }
        }
    } else {
        ReviewSidecarFile::default()
    };

    let normalized_note = note
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToString::to_string);
    let now_iso = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let reviewed_at = if status != HumanStatus::Pending || normalized_note.is_some() {
        Some(now_iso.clone())
    } else {
        None
    };

    let mut entry = sidecar
        .reviews
        .get(claim_id)
        .cloned()
        .unwrap_or_default();
    entry.status = status;
    entry.note = normalized_note;
    entry.reviewed_at = reviewed_at;

    sidecar.schema_version = SCHEMA_VERSION.to_string();
    sidecar.paper_id = paper_id.to_string();
    sidecar.ledger_file = ledger_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(LEDGER_FILENAME)
        .to_string();
    sidecar.updated_at = Some(now_iso);
    sidecar.reviews.insert(claim_id.to_string(), entry.clone());

    let mut serialized = serde_json::to_string_pretty(&sidecar)
        .context("serializing claim_evidence.reviews.json")?;
    serialized.push('\n');

    let parent = sidecar_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("sidecar path has no parent directory"))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("creating parent directory {}", parent.display()))?;

    let tmp_name = format!(
        ".{}.tmp.{}",
        sidecar_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("claim_evidence.reviews.json"),
        std::process::id()
    );
    let tmp_path = parent.join(tmp_name);
    fs::write(&tmp_path, serialized)
        .with_context(|| format!("writing temporary sidecar {}", tmp_path.display()))?;
    fs::rename(&tmp_path, &sidecar_path).with_context(|| {
        format!(
            "atomically replacing sidecar {} from {}",
            sidecar_path.display(),
            tmp_path.display()
        )
    })?;

    Ok((entry, sidecar))
}
