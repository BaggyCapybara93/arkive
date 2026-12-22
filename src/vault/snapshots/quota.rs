use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::storage::{hex, object_path, regular_file};
use super::{Entry, Manifest, initialized};
use crate::error::AppError;
use crate::vault::{self, CONTROL, VaultLock, combine, exists, invalid, io_at, require_directory};

const QUOTA_FILE: &str = "quota.json";
const QUOTA_FORMAT: &str = "arkive-quota";
const QUOTA_VERSION: u32 = 1;
const MAX_QUOTA_BYTES: usize = 64 * 1024;

/// The quota covers immutable snapshot manifests and deduplicated save objects.
/// It is a portable logical-byte limit, not a filesystem block-allocation limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Quota {
    format: String,
    version: u32,
    pub(super) max_bytes: u64,
    pub(super) warn_at_percent: u8,
}

#[derive(Debug, Serialize)]
struct QuotaReport {
    vault: String,
    configured: bool,
    stored_bytes: u64,
    max_bytes: Option<u64>,
    available_bytes: Option<u64>,
    warn_at_percent: Option<u8>,
}

#[derive(Debug)]
pub(super) struct QuotaAssessment {
    current_bytes: u64,
    additional_bytes: u64,
    projected_bytes: u64,
    quota: Quota,
}

fn quota_path(root: &Path) -> PathBuf {
    root.join(CONTROL).join(QUOTA_FILE)
}

fn validate_quota(quota: &Quota) -> Result<(), AppError> {
    if quota.format != QUOTA_FORMAT || quota.version != QUOTA_VERSION {
        return Err(invalid("Unsupported quota format/version"));
    }
    if quota.max_bytes == 0 {
        return Err(invalid("Quota maximum must be greater than zero"));
    }
    if !(1..100).contains(&quota.warn_at_percent) {
        return Err(invalid("Quota warning percentage must be between 1 and 99"));
    }
    Ok(())
}

pub(super) fn load_quota(root: &Path) -> Result<Option<Quota>, AppError> {
    let path = quota_path(root);
    if !exists(&path)? {
        return Ok(None);
    }
    regular_file(&path)?;
    let mut bytes = Vec::new();
    io_at(
        File::open(&path)?
            .take(MAX_QUOTA_BYTES as u64 + 1)
            .read_to_end(&mut bytes),
        "read quota configuration",
        &path,
    )?;
    if bytes.len() > MAX_QUOTA_BYTES {
        return Err(invalid("Quota configuration exceeds 64 KiB"));
    }
    let quota: Quota = serde_json::from_slice(&bytes)
        .map_err(|error| invalid(format!("Invalid quota configuration {path:?}: {error}")))?;
    validate_quota(&quota)?;
    Ok(Some(quota))
}

pub(super) fn stored_vault_bytes(root: &Path) -> Result<u64, AppError> {
    storage_bytes_in(&root.join(CONTROL).join("objects"))?
        .checked_add(storage_bytes_in(&root.join(CONTROL).join("snapshots"))?)
        .ok_or_else(|| invalid("Stored vault byte total overflow"))
}

fn storage_bytes_in(directory: &Path) -> Result<u64, AppError> {
    require_directory(directory)?;
    let mut total = 0u64;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = io_at(
            fs::symlink_metadata(&path),
            "inspect vault storage entry",
            &path,
        )?;
        if metadata.file_type().is_symlink() {
            return Err(invalid(format!(
                "Vault storage cannot contain symlinks: {path:?}"
            )));
        }
        let bytes = if metadata.is_dir() {
            storage_bytes_in(&path)?
        } else if metadata.is_file() {
            metadata.len()
        } else {
            return Err(invalid(format!(
                "Vault storage cannot contain special files: {path:?}"
            )));
        };
        total = total
            .checked_add(bytes)
            .ok_or_else(|| invalid("Stored vault byte total overflow"))?;
    }
    Ok(total)
}

pub(super) fn quota_assessment(
    root: &Path,
    manifest: &Manifest,
    manifest_bytes: &[u8],
) -> Result<Option<QuotaAssessment>, AppError> {
    let Some(quota) = load_quota(root)? else {
        return Ok(None);
    };
    let current_bytes = stored_vault_bytes(root)?;
    let mut additional_bytes = 0u64;
    let mut seen = BTreeSet::new();
    for entry in &manifest.entries {
        let Entry::File { sha256, size, .. } = entry else {
            continue;
        };
        if seen.insert(sha256) && !exists(&object_path(root, sha256))? {
            additional_bytes = additional_bytes
                .checked_add(*size)
                .ok_or_else(|| invalid("Additional snapshot byte total overflow"))?;
        }
    }
    let id = hex(&Sha256::digest(manifest_bytes));
    if !exists(&root.join(CONTROL).join("snapshots").join(id))? {
        additional_bytes = additional_bytes
            .checked_add(manifest_bytes.len() as u64)
            .ok_or_else(|| invalid("Additional snapshot byte total overflow"))?;
    }
    let projected_bytes = current_bytes
        .checked_add(additional_bytes)
        .ok_or_else(|| invalid("Projected vault byte total overflow"))?;
    Ok(Some(QuotaAssessment {
        current_bytes,
        additional_bytes,
        projected_bytes,
        quota,
    }))
}

fn quota_warning(assessment: &QuotaAssessment) -> bool {
    u128::from(assessment.projected_bytes) * 100
        >= u128::from(assessment.quota.max_bytes) * u128::from(assessment.quota.warn_at_percent)
}

pub(super) fn enforce_quota(
    assessment: Option<&QuotaAssessment>,
    acknowledge_warning: bool,
    dry_run: bool,
) -> Result<(), AppError> {
    let Some(assessment) = assessment else {
        return Ok(());
    };
    if assessment.projected_bytes > assessment.quota.max_bytes {
        return Err(invalid(format!(
            "Snapshot would exceed the vault quota: {} stored + {} new = {} bytes, maximum {} bytes",
            assessment.current_bytes,
            assessment.additional_bytes,
            assessment.projected_bytes,
            assessment.quota.max_bytes
        )));
    }
    if dry_run {
        println!(
            "[DRY-RUN] Quota projection: {} stored + {} new = {} of {} logical vault bytes",
            assessment.current_bytes,
            assessment.additional_bytes,
            assessment.projected_bytes,
            assessment.quota.max_bytes
        );
    }
    if quota_warning(assessment) && !acknowledge_warning {
        if dry_run {
            println!(
                "[DRY-RUN] Snapshot would use {} of {} quota bytes ({} new bytes), reaching the {}% warning threshold; a real snapshot would require --yes",
                assessment.projected_bytes,
                assessment.quota.max_bytes,
                assessment.additional_bytes,
                assessment.quota.warn_at_percent
            );
            return Ok(());
        }
        return Err(invalid(format!(
            "Snapshot would use {} of {} quota bytes ({} new bytes), reaching the {}% warning threshold. Retry with --yes to acknowledge.",
            assessment.projected_bytes,
            assessment.quota.max_bytes,
            assessment.additional_bytes,
            assessment.quota.warn_at_percent
        )));
    }
    Ok(())
}

pub(super) fn check_remote_quota(
    root: &Path,
    id: &str,
    manifest_size: usize,
    missing: &[(String, u64)],
) -> Result<(), AppError> {
    if let Some(quota) = load_quota(root)? {
        let manifest_exists = exists(&root.join(CONTROL).join("snapshots").join(id))?;
        let extra = missing.iter().try_fold(0u64, |sum, (_, size)| {
            sum.checked_add(*size)
                .ok_or_else(|| invalid("Remote snapshot size overflow"))
        })?;
        let extra = extra
            .checked_add(if manifest_exists {
                0
            } else {
                manifest_size as u64
            })
            .ok_or_else(|| invalid("Remote snapshot size overflow"))?;
        let current = stored_vault_bytes(root)?;
        let projected = current
            .checked_add(extra)
            .ok_or_else(|| invalid("Remote vault usage overflow"))?;
        if projected > quota.max_bytes {
            return Err(invalid("Remote snapshot would exceed the vault quota"));
        }
        if extra > 0
            && quota_warning(&QuotaAssessment {
                current_bytes: current,
                additional_bytes: extra,
                projected_bytes: projected,
                quota,
            })
        {
            return Err(invalid(
                "Remote snapshot would reach the vault quota warning threshold; prototype pushes cannot acknowledge quota warnings",
            ));
        }
    }
    Ok(())
}

fn parse_size(value: &str) -> Result<u64, AppError> {
    let value = value.trim().to_ascii_uppercase();
    let split = value
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(value.len());
    if split == 0
        || !value[split..]
            .trim()
            .chars()
            .all(|character| character.is_ascii_alphabetic())
    {
        return Err(invalid(format!(
            "Invalid quota size {value:?}; use a whole number with B, KiB, MiB, GiB, or TiB"
        )));
    }
    let amount: u64 = value[..split]
        .parse()
        .map_err(|_| invalid(format!("Invalid quota size: {value:?}")))?;
    let multiplier = match value[split..].trim() {
        "" | "B" => 1,
        "KB" | "KIB" => 1024,
        "MB" | "MIB" => 1024_u64.pow(2),
        "GB" | "GIB" => 1024_u64.pow(3),
        "TB" | "TIB" => 1024_u64.pow(4),
        unit => return Err(invalid(format!("Unsupported quota size unit: {unit}"))),
    };
    amount
        .checked_mul(multiplier)
        .ok_or_else(|| invalid("Quota size is too large"))
}

pub fn quota_set(
    path: &Path,
    max_size: &str,
    warn_at_percent: u8,
    dry_run: bool,
) -> Result<(), AppError> {
    let root = initialized(path)?;
    let quota = Quota {
        format: QUOTA_FORMAT.into(),
        version: QUOTA_VERSION,
        max_bytes: parse_size(max_size)?,
        warn_at_percent,
    };
    validate_quota(&quota)?;
    if dry_run {
        vault::ensure_unlocked(&root)?;
        let stored = stored_vault_bytes(&root)?;
        if stored > quota.max_bytes {
            return Err(invalid(format!(
                "Cannot set a {} byte quota below existing {} byte logical vault usage",
                quota.max_bytes, stored
            )));
        }
        println!(
            "[DRY-RUN] Would set a {} byte logical vault-storage quota with a {}% warning threshold at {root:?}; no configuration written",
            quota.max_bytes, quota.warn_at_percent
        );
        return Ok(());
    }
    let lock = VaultLock::acquire(&root)?;
    let result = (|| {
        initialized(&root)?;
        let stored = stored_vault_bytes(&root)?;
        if stored > quota.max_bytes {
            return Err(invalid(format!(
                "Cannot set a {} byte quota below existing {} byte logical vault usage",
                quota.max_bytes, stored
            )));
        }
        let bytes = serde_json::to_vec_pretty(&quota)
            .map_err(|error| invalid(format!("Could not encode quota configuration: {error}")))?;
        vault::with_scratch(&root, |scratch| {
            let staged = scratch.join(QUOTA_FILE);
            vault::write_new(&staged, &bytes)?;
            let destination = quota_path(&root);
            io_at(
                fs::rename(&staged, &destination),
                "publish quota configuration",
                &destination,
            )?;
            if load_quota(&root)? != Some(quota.clone()) {
                return Err(invalid("Published quota configuration did not verify"));
            }
            Ok(())
        })
    })();
    combine(result, lock.release())?;
    println!(
        "Vault quota set: {} logical vault bytes maximum; --yes is required at {}% or above",
        quota.max_bytes, quota.warn_at_percent
    );
    Ok(())
}

pub fn quota_show(path: &Path, json: bool) -> Result<(), AppError> {
    let root = initialized(path)?;
    let quota = load_quota(&root)?;
    let stored_bytes = stored_vault_bytes(&root)?;
    let report = QuotaReport {
        vault: root.display().to_string(),
        configured: quota.is_some(),
        stored_bytes,
        max_bytes: quota.as_ref().map(|quota| quota.max_bytes),
        available_bytes: quota
            .as_ref()
            .map(|quota| quota.max_bytes.saturating_sub(stored_bytes)),
        warn_at_percent: quota.as_ref().map(|quota| quota.warn_at_percent),
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|error| invalid(format!("Could not encode quota report: {error}")))?
        );
    } else if let Some(quota) = quota {
        println!(
            "Quota: {} of {} logical vault bytes used; {} bytes available; warning at {}%",
            stored_bytes,
            quota.max_bytes,
            quota.max_bytes.saturating_sub(stored_bytes),
            quota.warn_at_percent
        );
    } else {
        println!("No quota configured; {stored_bytes} logical vault bytes currently stored");
    }
    Ok(())
}
