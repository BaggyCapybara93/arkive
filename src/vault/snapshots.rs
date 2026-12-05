//! Immutable, content-addressed snapshots. Only a published manifest is a snapshot.
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{CONTROL, VaultLock, combine, exists, invalid, io_at, require_directory};
use crate::error::AppError;
use crate::file_module::ops::create_temp_dir_sibling;

const FORMAT: &str = "arkive-snapshot";
const VERSION: u32 = 1;
const MAX_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENTRIES: usize = 100_000;
const MAX_DEPTH: usize = 128;
const SNAPSHOT_IO_BUFFER_BYTES: usize = 128 * 1024;
const MAX_SCAN_WORKERS: usize = 4;
const MIN_FILES_PER_SCAN_WORKER: usize = 4;
const QUOTA_FILE: &str = "quota.json";
const QUOTA_FORMAT: &str = "arkive-quota";
const QUOTA_VERSION: u32 = 1;
const MAX_QUOTA_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Entry {
    Directory {
        path: String,
    },
    File {
        path: String,
        sha256: String,
        size: u64,
    },
}

impl Entry {
    fn path(&self) -> &str {
        match self {
            Self::Directory { path } | Self::File { path, .. } => path,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: String,
    version: u32,
    created_at: DateTime<Utc>,
    label: Option<String>,
    source_name: String,
    entries: Vec<Entry>,
}

#[derive(Debug, Serialize)]
struct Snapshot {
    id: String,
    #[serde(flatten)]
    manifest: Manifest,
}

/// The quota covers immutable snapshot manifests and deduplicated save objects.
/// It is a portable logical-byte limit, not a filesystem block-allocation limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Quota {
    format: String,
    version: u32,
    max_bytes: u64,
    warn_at_percent: u8,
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
struct QuotaAssessment {
    current_bytes: u64,
    additional_bytes: u64,
    projected_bytes: u64,
    quota: Quota,
}

fn initialized(path: &Path) -> Result<PathBuf, AppError> {
    let root = super::root(path)?;
    if !super::validate(&root)? {
        return Err(invalid(format!(
            "No vault at {root:?}; run vault init first"
        )));
    }
    Ok(root)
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

fn load_quota(root: &Path) -> Result<Option<Quota>, AppError> {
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

fn stored_vault_bytes(root: &Path) -> Result<u64, AppError> {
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

fn quota_assessment(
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

fn enforce_quota(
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
        super::ensure_unlocked(&root)?;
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
        super::with_scratch(&root, |scratch| {
            let staged = scratch.join(QUOTA_FILE);
            super::write_new(&staged, &bytes)?;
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

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        result.push(DIGITS[(byte >> 4) as usize] as char);
        result.push(DIGITS[(byte & 15) as usize] as char);
    }
    result
}

fn component(name: &str) -> Result<(), AppError> {
    if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\\', ':', '\0']) {
        return Err(invalid(format!(
            "Unsupported snapshot path component: {name:?}"
        )));
    }
    Ok(())
}

fn label_check(label: Option<&str>) -> Result<(), AppError> {
    if label.is_some_and(|label| label.len() > 256) {
        return Err(invalid("Snapshot labels must be at most 256 UTF-8 bytes"));
    }
    Ok(())
}

fn regular_file(path: &Path) -> Result<fs::Metadata, AppError> {
    let metadata = io_at(fs::symlink_metadata(path), "inspect regular file", path)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(invalid(format!(
            "Expected a regular file, not a link or special file: {path:?}"
        )));
    }
    Ok(metadata)
}

#[cfg(unix)]
fn open_snapshot_file(path: &Path) -> Result<File, AppError> {
    use rustix::fs::{Mode, OFlags, open};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = open(path, flags, Mode::empty())
        .map(File::from)
        .map_err(std::io::Error::from);
    io_at(file, "open snapshot file", path)
}

#[cfg(not(unix))]
fn open_snapshot_file(path: &Path) -> Result<File, AppError> {
    io_at(File::open(path), "open snapshot file", path)
}

/// Stream files to keep memory bounded, optionally capturing the bytes in staging.
fn hash_file(path: &Path, mut output: Option<&mut File>) -> Result<(String, u64), AppError> {
    regular_file(path)?;
    let mut file = open_snapshot_file(path)?;
    let before = file.metadata()?;
    if !before.is_file() {
        return Err(invalid(format!(
            "Source changed type while opening {path:?}"
        )));
    }
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buffer = [0; SNAPSHOT_IO_BUFFER_BYTES];
    loop {
        let count = io_at(file.read(&mut buffer), "read snapshot file", path)?;
        if count == 0 {
            break;
        }
        if let Some(output) = &mut output {
            io_at(
                output.write_all(&buffer[..count]),
                "stage snapshot bytes from",
                path,
            )?;
        }
        hasher.update(&buffer[..count]);
        size = size
            .checked_add(count as u64)
            .ok_or_else(|| invalid("Snapshot file is too large"))?;
    }
    let after = file.metadata()?;
    if before.len() != size || after.len() != size || before.modified()? != after.modified()? {
        return Err(invalid(format!(
            "File changed while reading {path:?}; close the game and retry"
        )));
    }
    Ok((hex(&hasher.finalize()), size))
}

fn scan(source: &Path) -> Result<Vec<Entry>, AppError> {
    let mut entries = Vec::new();
    scan_entry(source, "", 0, &mut entries)?;
    entries.sort_by(|left, right| left.path().cmp(right.path()));
    let file_count = entries
        .iter()
        .filter(|entry| matches!(entry, Entry::File { .. }))
        .count();
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    let workers = available
        .min(MAX_SCAN_WORKERS)
        .min((file_count / MIN_FILES_PER_SCAN_WORKER).max(1));
    let chunk_size = entries.len().div_ceil(workers).max(1);
    std::thread::scope(|scope| -> Result<(), AppError> {
        let handles: Vec<_> = entries
            .chunks_mut(chunk_size)
            .map(|chunk| {
                scope.spawn(move || -> Result<(), AppError> {
                    for entry in chunk {
                        if let Entry::File { path, sha256, size } = entry {
                            let full_path = if path.is_empty() {
                                source.to_path_buf()
                            } else {
                                source.join(path.as_str())
                            };
                            (*sha256, *size) = hash_file(&full_path, None)?;
                        }
                    }
                    Ok(())
                })
            })
            .collect();
        for handle in handles {
            handle
                .join()
                .map_err(|_| invalid("Snapshot hash worker panicked"))??;
        }
        Ok(())
    })?;
    Ok(entries)
}

fn scan_entry(
    source: &Path,
    relative: &str,
    depth: usize,
    entries: &mut Vec<Entry>,
) -> Result<(), AppError> {
    if depth > MAX_DEPTH || entries.len() >= MAX_ENTRIES {
        return Err(invalid(
            "Snapshot exceeds 128 directory levels or 100,000 entries",
        ));
    }
    let path = source.join(relative);
    // Joining an empty path adds a trailing separator, which is invalid for file roots.
    let path = if relative.is_empty() { source } else { &path };
    let metadata = io_at(fs::symlink_metadata(path), "inspect save path", path)?;
    if metadata.file_type().is_symlink() {
        return Err(invalid(format!(
            "Snapshot sources cannot contain symlinks: {path:?}"
        )));
    }
    if metadata.is_dir() {
        entries.push(Entry::Directory {
            path: relative.into(),
        });
        for child in fs::read_dir(path)? {
            let child = child?;
            let name = child.file_name().into_string().map_err(|_| {
                invalid(format!("Snapshot paths must be UTF-8: {:?}", child.path()))
            })?;
            component(&name)?;
            let relative = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            scan_entry(source, &relative, depth + 1, entries)?;
        }
    } else if metadata.is_file() {
        entries.push(Entry::File {
            path: relative.into(),
            sha256: String::new(),
            size: 0,
        });
    } else {
        return Err(invalid(format!(
            "Snapshot sources cannot contain special files: {path:?}"
        )));
    }
    Ok(())
}

fn object_path(root: &Path, hash: &str) -> PathBuf {
    root.join(CONTROL).join("objects").join(hash)
}

fn verify_object(root: &Path, hash: &str, size: u64) -> Result<(), AppError> {
    if !valid_id(hash) {
        return Err(invalid("Invalid SHA-256 object identifier"));
    }
    let directory = object_path(root, hash);
    require_directory(&directory)?;
    let data = directory.join("data");
    if hash_file(&data, None)? != (hash.into(), size) {
        return Err(invalid(format!(
            "Corrupt snapshot object {hash}: hash or size mismatch"
        )));
    }
    Ok(())
}

/// Directory publication avoids relying on hard-link support on SMB/NFS shares.
/// A complete object/snapshot directory is nonempty, so rename cannot replace it.
/// Cooperating writers must hold VaultLock throughout this operation.
fn publish(staged: &Path, destination: &Path) -> Result<(), AppError> {
    if exists(destination)? {
        return Err(invalid(format!(
            "Refusing to overwrite vault entry {destination:?}"
        )));
    }
    io_at(
        fs::rename(staged, destination),
        "publish vault entry",
        destination,
    )
}

fn store_object(
    root: &Path,
    scratch: &Path,
    source: &Path,
    hash: &str,
    size: u64,
) -> Result<(), AppError> {
    let destination = object_path(root, hash);
    if exists(&destination)? {
        // Never silently reuse or repair a corrupt object shared by older snapshots.
        return verify_object(root, hash, size);
    }
    let staged = scratch.join(hash);
    io_at(fs::create_dir(&staged), "stage object directory", &staged)?;
    let data = staged.join("data");
    let mut output = io_at(
        OpenOptions::new().write(true).create_new(true).open(&data),
        "stage object file",
        &data,
    )?;
    let captured = hash_file(source, Some(&mut output))?;
    io_at(output.sync_all(), "flush object file", &data)?;
    drop(output);
    if captured != (hash.into(), size) {
        return Err(invalid(format!(
            "Source changed while capturing {source:?}; close the game and retry"
        )));
    }
    if hash_file(&data, None)? != captured {
        return Err(invalid(format!(
            "Staged object failed SHA-256 verification: {data:?}"
        )));
    }
    publish(&staged, &destination)?;
    verify_object(root, hash, size)
}

fn totals(manifest: &Manifest) -> Result<(usize, u64), AppError> {
    let mut files = 0;
    let mut bytes = 0u64;
    for entry in &manifest.entries {
        if let Entry::File { size, .. } = entry {
            files += 1;
            bytes = bytes
                .checked_add(*size)
                .ok_or_else(|| invalid("Snapshot total size overflow"))?;
        }
    }
    Ok((files, bytes))
}

fn validate_manifest(manifest: &Manifest) -> Result<(), AppError> {
    if manifest.format != FORMAT || manifest.version != VERSION {
        return Err(invalid("Unsupported snapshot format/version"));
    }
    label_check(manifest.label.as_deref())?;
    component(&manifest.source_name)?;
    if manifest.entries.is_empty() || manifest.entries.len() > MAX_ENTRIES {
        return Err(invalid(
            "Snapshot must contain between 1 and 100,000 entries",
        ));
    }
    let mut directories = BTreeSet::new();
    let mut paths = BTreeSet::new();
    for entry in &manifest.entries {
        let path = entry.path();
        if !paths.insert(path) {
            return Err(invalid(format!("Duplicate snapshot path: {path:?}")));
        }
        if !path.is_empty() {
            if path.split('/').count() > MAX_DEPTH {
                return Err(invalid("Snapshot path exceeds 128 components"));
            }
            for name in path.split('/') {
                component(name)?;
            }
            let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
            if !directories.contains(parent) {
                return Err(invalid(format!(
                    "Missing parent directory for snapshot path {path:?}"
                )));
            }
        } else if !directories.is_empty() || paths.len() != 1 {
            return Err(invalid("Snapshot root must be the first entry"));
        }
        match entry {
            Entry::Directory { .. } => {
                directories.insert(path);
            }
            Entry::File { sha256, .. } if !valid_id(sha256) => {
                return Err(invalid("Invalid snapshot object hash"));
            }
            Entry::File { .. } => {}
        }
    }
    if !paths.contains("") {
        return Err(invalid("Snapshot root entry is missing"));
    }
    totals(manifest)?;
    Ok(())
}

fn load(root: &Path, id: &str) -> Result<Snapshot, AppError> {
    if !valid_id(id) {
        return Err(invalid(
            "Snapshot ID must be 64 lowercase hexadecimal characters",
        ));
    }
    let directory = root.join(CONTROL).join("snapshots").join(id);
    require_directory(&directory)?;
    let path = directory.join("manifest.json");
    regular_file(&path)?;
    let mut bytes = Vec::new();
    io_at(
        File::open(&path)?
            .take(MAX_MANIFEST_BYTES as u64 + 1)
            .read_to_end(&mut bytes),
        "read snapshot manifest",
        &path,
    )?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(invalid("Snapshot manifest exceeds 16 MiB"));
    }
    if hex(&Sha256::digest(&bytes)) != id {
        return Err(invalid(format!("Snapshot manifest SHA-256 mismatch: {id}")));
    }
    let manifest: Manifest = serde_json::from_slice(&bytes)
        .map_err(|error| invalid(format!("Invalid snapshot manifest {id}: {error}")))?;
    validate_manifest(&manifest)?;
    Ok(Snapshot {
        id: id.into(),
        manifest,
    })
}

fn encode_manifest(manifest: &Manifest) -> Result<Vec<u8>, AppError> {
    validate_manifest(manifest)?;
    let bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|error| invalid(format!("Could not encode snapshot: {error}")))?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(invalid("Snapshot manifest exceeds 16 MiB"));
    }
    Ok(bytes)
}

fn save_manifest(root: &Path, scratch: &Path, bytes: &[u8]) -> Result<String, AppError> {
    let id = hex(&Sha256::digest(bytes));
    let destination = root.join(CONTROL).join("snapshots").join(&id);
    if exists(&destination)? {
        load(root, &id)?;
        return Ok(id);
    }
    let staged = scratch.join("snapshot");
    fs::create_dir(&staged)?;
    super::write_new(&staged.join("manifest.json"), bytes)?;
    publish(&staged, &destination)?;
    load(root, &id)?;
    Ok(id)
}

fn capture(
    root: &Path,
    source: &Path,
    label: Option<String>,
    scratch: Option<&Path>,
    acknowledge_quota_warning: bool,
) -> Result<Snapshot, AppError> {
    label_check(label.as_deref())?;
    let source: PathBuf = source.components().collect();
    let metadata = io_at(
        fs::symlink_metadata(&source),
        "inspect snapshot source",
        &source,
    )?;
    if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
        return Err(invalid(
            "Snapshot source must be a regular file or directory, not a symlink",
        ));
    }
    let source = fs::canonicalize(&source)?;
    if source.starts_with(root) || root.starts_with(&source) {
        return Err(invalid("Snapshot source and vault must not overlap"));
    }
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("Snapshot source must have a UTF-8 file name"))?
        .to_owned();
    component(&source_name)?;
    let manifest = Manifest {
        format: FORMAT.into(),
        version: VERSION,
        created_at: Utc::now(),
        label,
        source_name,
        entries: scan(&source)?,
    };
    let bytes = encode_manifest(&manifest)?;
    let quota = quota_assessment(root, &manifest, &bytes)?;
    enforce_quota(quota.as_ref(), acknowledge_quota_warning, scratch.is_none())?;
    let mut objects = BTreeMap::new();
    for entry in &manifest.entries {
        if let Entry::File { path, sha256, size } = entry {
            if let Some(previous) = objects.insert(sha256, *size) {
                if previous != *size {
                    return Err(invalid("Conflicting sizes for the same object hash"));
                }
                continue;
            }
            let file = if path.is_empty() {
                source.clone()
            } else {
                source.join(path)
            };
            match scratch {
                Some(scratch) => store_object(root, scratch, &file, sha256, *size)?,
                None if exists(&object_path(root, sha256))? => verify_object(root, sha256, *size)?,
                None => {}
            }
        }
    }
    ensure_unchanged(&source, &manifest.entries)?;
    let id = match scratch {
        Some(scratch) => save_manifest(root, scratch, &bytes)?,
        None => String::new(),
    };
    Ok(Snapshot { id, manifest })
}

fn ensure_unchanged(source: &Path, expected: &[Entry]) -> Result<(), AppError> {
    if scan(source)? != expected {
        return Err(invalid(
            "Save tree changed during snapshot; close the game and retry. No snapshot was published.",
        ));
    }
    Ok(())
}

#[cfg(test)]
pub fn create(
    path: &Path,
    source: &Path,
    label: Option<String>,
    dry_run: bool,
) -> Result<(), AppError> {
    create_selected(path, Some(source), None, label, dry_run, false)
}

pub fn create_selected(
    path: &Path,
    source: Option<&Path>,
    profile: Option<&str>,
    label: Option<String>,
    dry_run: bool,
    acknowledge_quota_warning: bool,
) -> Result<(), AppError> {
    let root = initialized(path)?;
    let source = match (source, profile) {
        (Some(_), Some(_)) => {
            return Err(invalid(
                "Provide either a source path or --profile, not both",
            ));
        }
        (Some(source), None) => source.to_path_buf(),
        (None, Some(profile)) => super::profiles::source(&root, profile)?,
        (None, None) => return Err(invalid("Provide a source path or --profile")),
    };
    if dry_run {
        super::ensure_unlocked(&root)?;
        let snapshot = capture(&root, &source, label, None, acknowledge_quota_warning)?;
        let (files, bytes) = totals(&snapshot.manifest)?;
        println!(
            "[DRY-RUN] Would snapshot {source:?}: {files} files, {bytes} bytes; no objects or manifest written"
        );
        return Ok(());
    }
    let lock = VaultLock::acquire(&root)?;
    let mut snapshot = None;
    let result = (|| {
        initialized(&root)?;
        super::with_scratch(&root, |scratch| {
            snapshot = Some(capture(
                &root,
                &source,
                label,
                Some(scratch),
                acknowledge_quota_warning,
            )?);
            Ok(())
        })
    })();
    combine(result, lock.release())?;
    let snapshot = snapshot.expect("successful capture has a snapshot");
    let (files, bytes) = totals(&snapshot.manifest)?;
    println!(
        "Snapshot {} created: {files} files, {bytes} bytes",
        snapshot.id
    );
    if let Some(quota) = load_quota(&root)? {
        let stored = stored_vault_bytes(&root)?;
        println!(
            "Quota usage: {stored} of {} logical vault bytes (warning at {}%)",
            quota.max_bytes, quota.warn_at_percent
        );
    }
    Ok(())
}

fn history(root: &Path) -> Result<Vec<Snapshot>, AppError> {
    let mut snapshots = Vec::new();
    for entry in fs::read_dir(root.join(CONTROL).join("snapshots"))? {
        let entry = entry?;
        let id = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid("Invalid snapshot directory name"))?;
        snapshots.push(load(root, &id)?);
    }
    snapshots.sort_by(|left, right| {
        right
            .manifest
            .created_at
            .cmp(&left.manifest.created_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    Ok(snapshots)
}

pub fn list(path: &Path, json: bool) -> Result<(), AppError> {
    let root = initialized(path)?;
    let snapshots = history(&root)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&snapshots).map_err(|error| invalid(error.to_string()))?
        );
    } else if snapshots.is_empty() {
        println!("No snapshots in {root:?}");
    } else {
        for snapshot in snapshots {
            let (files, bytes) = totals(&snapshot.manifest)?;
            println!(
                "{}  {}  {} files  {} bytes  source={:?}  label={:?}",
                snapshot.id,
                snapshot.manifest.created_at.to_rfc3339(),
                files,
                bytes,
                snapshot.manifest.source_name,
                snapshot.manifest.label.as_deref().unwrap_or("")
            );
        }
    }
    Ok(())
}

fn verify_loaded(root: &Path, snapshot: &Snapshot) -> Result<usize, AppError> {
    let mut verified = BTreeSet::new();
    for entry in &snapshot.manifest.entries {
        if let Entry::File { sha256, size, .. } = entry
            && verified.insert((sha256, size))
        {
            verify_object(root, sha256, *size)?;
        }
    }
    Ok(verified.len())
}

#[derive(Debug, Serialize)]
struct HealthReport {
    vault: String,
    snapshots: usize,
    referenced_objects: usize,
    stored_objects: usize,
    stored_bytes: u64,
    orphaned_objects: usize,
    orphaned_bytes: u64,
    issues: Vec<String>,
}

#[derive(Debug)]
struct ReclaimableObject {
    path: PathBuf,
}

#[derive(Debug)]
struct Audit {
    report: HealthReport,
    reclaimable: Vec<ReclaimableObject>,
}

fn inspect_stored_object(root: &Path, hash: &str) -> Result<u64, AppError> {
    let directory = object_path(root, hash);
    require_directory(&directory)?;
    let data = directory.join("data");
    let (actual, size) = hash_file(&data, None)?;
    if actual != hash {
        return Err(invalid(format!(
            "Object {hash} has SHA-256 {actual}, not its directory hash"
        )));
    }
    Ok(size)
}

fn audit(root: &Path) -> Result<Audit, AppError> {
    let mut issues = Vec::new();
    let mut references = BTreeMap::new();
    let snapshots_dir = root.join(CONTROL).join("snapshots");
    let mut snapshot_count = 0;

    for entry in fs::read_dir(&snapshots_dir)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = io_at(fs::symlink_metadata(&path), "inspect snapshot entry", &path)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            issues.push(format!(
                "Snapshot entry is not a regular directory: {path:?}"
            ));
            continue;
        }
        let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
            issues.push(format!("Snapshot entry has a non-UTF-8 name: {path:?}"));
            continue;
        };
        if !valid_id(&id) {
            issues.push(format!("Snapshot directory has an invalid ID: {path:?}"));
            continue;
        }
        let snapshot = match load(root, &id) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                issues.push(format!("Snapshot {id} is invalid: {error}"));
                continue;
            }
        };
        snapshot_count += 1;
        for entry in snapshot.manifest.entries {
            if let Entry::File { sha256, size, .. } = entry
                && let Some(previous) = references.insert(sha256.clone(), size)
                && previous != size
            {
                issues.push(format!(
                    "Object {sha256} is referenced with conflicting sizes: {previous} and {size}"
                ));
            }
        }
    }

    let objects_dir = root.join(CONTROL).join("objects");
    let mut stored = BTreeMap::new();
    let mut stored_bytes = 0u64;
    for entry in fs::read_dir(&objects_dir)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = io_at(fs::symlink_metadata(&path), "inspect object entry", &path)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            issues.push(format!("Object entry is not a regular directory: {path:?}"));
            continue;
        }
        let Some(hash) = entry.file_name().to_str().map(str::to_owned) else {
            issues.push(format!("Object entry has a non-UTF-8 name: {path:?}"));
            continue;
        };
        if !valid_id(&hash) {
            issues.push(format!("Object directory has an invalid hash: {path:?}"));
            continue;
        }
        match inspect_stored_object(root, &hash) {
            Ok(bytes) => {
                stored_bytes = stored_bytes
                    .checked_add(bytes)
                    .ok_or_else(|| invalid("Stored object byte total overflow"))?;
                stored.insert(hash, Some(bytes));
            }
            Err(error) => {
                issues.push(format!("Object {hash} is invalid: {error}"));
                stored.insert(hash, None);
            }
        }
    }

    for (hash, expected_size) in &references {
        match stored.get(hash) {
            None => issues.push(format!("Referenced object is missing: {hash}")),
            Some(Some(actual_size)) if actual_size != expected_size => issues.push(format!(
                "Referenced object {hash} has size {actual_size}, expected {expected_size}"
            )),
            Some(Some(_)) | Some(None) => {}
        }
    }

    let mut reclaimable = Vec::new();
    let mut orphaned_bytes = 0u64;
    for (hash, size) in &stored {
        let Some(bytes) = size else {
            continue;
        };
        if !references.contains_key(hash) {
            orphaned_bytes = orphaned_bytes
                .checked_add(*bytes)
                .ok_or_else(|| invalid("Orphaned object byte total overflow"))?;
            reclaimable.push(ReclaimableObject {
                path: object_path(root, hash),
            });
        }
    }

    Ok(Audit {
        report: HealthReport {
            vault: root.display().to_string(),
            snapshots: snapshot_count,
            referenced_objects: references.len(),
            stored_objects: stored.len(),
            stored_bytes,
            orphaned_objects: reclaimable.len(),
            orphaned_bytes,
            issues,
        },
        reclaimable,
    })
}

fn print_health(report: &HealthReport, json: bool) -> Result<(), AppError> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(report)
                .map_err(|error| invalid(format!("Could not encode health report: {error}")))?
        );
        return Ok(());
    }

    if report.issues.is_empty() {
        println!("Vault healthy: {:?}", report.vault);
    } else {
        println!("Vault health: {} issue(s)", report.issues.len());
        for issue in &report.issues {
            println!("- {issue}");
        }
    }
    println!(
        "{} snapshot(s), {} stored object(s), {} referenced object(s), {} orphaned object(s) ({} bytes)",
        report.snapshots,
        report.stored_objects,
        report.referenced_objects,
        report.orphaned_objects,
        report.orphaned_bytes
    );
    Ok(())
}

pub fn health(path: &Path, json: bool) -> Result<(), AppError> {
    let root = initialized(path)?;
    super::ensure_unlocked(&root)?;
    let audit = audit(&root)?;
    print_health(&audit.report, json)
}

#[derive(Debug, Serialize)]
struct GcReport {
    vault: String,
    dry_run: bool,
    objects: usize,
    bytes: u64,
}

fn print_gc(report: &GcReport, json: bool) -> Result<(), AppError> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(report).map_err(|error| invalid(format!(
                "Could not encode garbage-collection report: {error}"
            )))?
        );
    } else if report.dry_run {
        println!(
            "[DRY-RUN] Would remove {} unreferenced object(s) ({} bytes) from {:?}; no files written",
            report.objects, report.bytes, report.vault
        );
    } else {
        println!(
            "Garbage collection removed {} unreferenced object(s) ({} bytes) from {:?}",
            report.objects, report.bytes, report.vault
        );
    }
    Ok(())
}

fn require_auditable(audit: &Audit) -> Result<(), AppError> {
    if audit.report.issues.is_empty() {
        Ok(())
    } else {
        Err(invalid(format!(
            "Refusing garbage collection: vault health found {} issue(s); run `arkive vault health` for details",
            audit.report.issues.len()
        )))
    }
}

pub fn gc(path: &Path, dry_run: bool, json: bool) -> Result<(), AppError> {
    let root = initialized(path)?;
    if dry_run {
        super::ensure_unlocked(&root)?;
        let audit = audit(&root)?;
        require_auditable(&audit)?;
        let report = GcReport {
            vault: root.display().to_string(),
            dry_run: true,
            objects: audit.reclaimable.len(),
            bytes: audit.report.orphaned_bytes,
        };
        return print_gc(&report, json);
    }

    let lock = VaultLock::acquire(&root)?;
    let mut report = None;
    let result = (|| {
        initialized(&root)?;
        let audit = audit(&root)?;
        require_auditable(&audit)?;
        for object in &audit.reclaimable {
            let metadata = io_at(
                fs::symlink_metadata(&object.path),
                "inspect reclaimable object",
                &object.path,
            )?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(invalid(format!(
                    "Reclaimable object changed before deletion: {:?}",
                    object.path
                )));
            }
            io_at(
                fs::remove_dir_all(&object.path),
                "remove unreferenced object",
                &object.path,
            )?;
        }
        report = Some(GcReport {
            vault: root.display().to_string(),
            dry_run: false,
            objects: audit.reclaimable.len(),
            bytes: audit.report.orphaned_bytes,
        });
        Ok(())
    })();
    combine(result, lock.release())?;
    print_gc(
        &report.expect("successful garbage collection creates a report"),
        json,
    )
}

#[derive(Debug, Serialize)]
struct PrunedSnapshot {
    id: String,
    created_at: DateTime<Utc>,
    label: Option<String>,
}

#[derive(Debug, Serialize)]
struct PruneReport {
    vault: String,
    dry_run: bool,
    keep_last: usize,
    older_than_days: Option<u64>,
    protected: Vec<String>,
    retained: usize,
    removed: Vec<PrunedSnapshot>,
}

#[derive(Debug)]
struct PrunePlan {
    report: PruneReport,
}

fn prune_plan(
    root: &Path,
    snapshots: &[Snapshot],
    keep_last: usize,
    older_than_days: Option<u64>,
    protected: &[String],
    dry_run: bool,
) -> Result<PrunePlan, AppError> {
    if keep_last == 0 {
        return Err(invalid("--keep-last must be at least 1"));
    }

    let snapshot_ids: BTreeSet<_> = snapshots
        .iter()
        .map(|snapshot| snapshot.id.as_str())
        .collect();
    let mut protected_ids = BTreeSet::new();
    for id in protected {
        if !valid_id(id) {
            return Err(invalid(format!(
                "Protected snapshot ID must be 64 lowercase hexadecimal characters: {id:?}"
            )));
        }
        if !snapshot_ids.contains(id.as_str()) {
            return Err(invalid(format!("Protected snapshot was not found: {id}")));
        }
        protected_ids.insert(id.clone());
    }

    let retained_ids: BTreeSet<_> = snapshots
        .iter()
        .take(keep_last)
        .map(|snapshot| snapshot.id.as_str())
        .chain(protected_ids.iter().map(String::as_str))
        .collect();
    let cutoff = older_than_days
        .map(|days| Utc::now() - chrono::Duration::days(days.min(i64::MAX as u64) as i64));
    let removed: Vec<_> = snapshots
        .iter()
        .rev()
        .filter(|snapshot| {
            !retained_ids.contains(snapshot.id.as_str())
                && (cutoff.is_none_or(|cutoff| snapshot.manifest.created_at < cutoff))
        })
        .map(|snapshot| PrunedSnapshot {
            id: snapshot.id.clone(),
            created_at: snapshot.manifest.created_at,
            label: snapshot.manifest.label.clone(),
        })
        .collect();

    Ok(PrunePlan {
        report: PruneReport {
            vault: root.display().to_string(),
            dry_run,
            keep_last,
            older_than_days,
            protected: protected_ids.into_iter().collect(),
            retained: snapshots.len() - removed.len(),
            removed,
        },
    })
}

fn print_prune(report: &PruneReport, json: bool) -> Result<(), AppError> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(report)
                .map_err(|error| invalid(format!("Could not encode prune report: {error}")))?
        );
        return Ok(());
    }

    if report.dry_run {
        println!(
            "[DRY-RUN] Would remove {} snapshot(s) from {:?}; {} would remain",
            report.removed.len(),
            report.vault,
            report.retained
        );
    } else {
        println!(
            "Pruned {} snapshot(s) from {:?}; {} remain",
            report.removed.len(),
            report.vault,
            report.retained
        );
    }
    for snapshot in &report.removed {
        println!(
            "{}  {}  label={:?}",
            snapshot.id,
            snapshot.created_at.to_rfc3339(),
            snapshot.label.as_deref().unwrap_or("")
        );
    }
    Ok(())
}

pub fn prune(
    path: &Path,
    keep_last: usize,
    older_than_days: Option<u64>,
    protected: &[String],
    dry_run: bool,
    json: bool,
) -> Result<(), AppError> {
    let root = initialized(path)?;
    if dry_run {
        super::ensure_unlocked(&root)?;
        let audit = audit(&root)?;
        require_auditable(&audit)?;
        let plan = prune_plan(
            &root,
            &history(&root)?,
            keep_last,
            older_than_days,
            protected,
            true,
        )?;
        return print_prune(&plan.report, json);
    }

    let lock = VaultLock::acquire(&root)?;
    let mut report = None;
    let result = (|| {
        initialized(&root)?;
        let audit = audit(&root)?;
        require_auditable(&audit)?;
        let snapshots = history(&root)?;
        let plan = prune_plan(
            &root,
            &snapshots,
            keep_last,
            older_than_days,
            protected,
            false,
        )?;

        for snapshot in &plan.report.removed {
            let directory = root.join(CONTROL).join("snapshots").join(&snapshot.id);
            require_directory(&directory)?;
        }
        for snapshot in &plan.report.removed {
            let directory = root.join(CONTROL).join("snapshots").join(&snapshot.id);
            io_at(
                fs::remove_dir_all(&directory),
                "remove pruned snapshot",
                &directory,
            )?;
        }
        report = Some(plan.report);
        Ok(())
    })();
    combine(result, lock.release())?;
    print_prune(&report.expect("successful pruning creates a report"), json)
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum ChangeKind {
    Added,
    Modified,
    Removed,
    TypeChanged,
}

#[derive(Debug, Serialize)]
struct Change {
    change: ChangeKind,
    path: String,
    previous: Option<Entry>,
    current: Option<Entry>,
}

#[derive(Debug, Serialize)]
struct DiffReport {
    snapshot: Option<String>,
    source: String,
    changes: Vec<Change>,
}

fn compare_entries(previous: &[Entry], current: &[Entry]) -> Vec<Change> {
    let previous: BTreeMap<_, _> = previous
        .iter()
        .map(|entry| (entry.path().to_owned(), entry.clone()))
        .collect();
    let current: BTreeMap<_, _> = current
        .iter()
        .map(|entry| (entry.path().to_owned(), entry.clone()))
        .collect();
    let paths: BTreeSet<_> = previous.keys().chain(current.keys()).cloned().collect();

    paths
        .into_iter()
        .filter_map(|path| {
            let old = previous.get(&path);
            let new = current.get(&path);
            let change = match (old, new) {
                (Some(old), Some(new)) if old == new => return None,
                (Some(old), Some(new)) if entry_kind(old) != entry_kind(new) => {
                    ChangeKind::TypeChanged
                }
                (Some(_), Some(_)) => ChangeKind::Modified,
                (None, Some(_)) => ChangeKind::Added,
                (Some(_), None) => ChangeKind::Removed,
                (None, None) => return None,
            };
            Some(Change {
                change,
                path,
                previous: old.cloned(),
                current: new.cloned(),
            })
        })
        .collect()
}

fn comparison_source(root: &Path, source: &Path) -> Result<PathBuf, AppError> {
    let source: PathBuf = source.components().collect();
    let metadata = io_at(
        fs::symlink_metadata(&source),
        "inspect comparison source",
        &source,
    )?;
    if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
        return Err(invalid(
            "Comparison source must be a regular file or directory, not a symlink",
        ));
    }
    let source = fs::canonicalize(&source)?;
    if source.starts_with(root) || root.starts_with(&source) {
        return Err(invalid("Comparison source and vault must not overlap"));
    }
    Ok(source)
}

#[cfg(test)]
fn build_report(
    root: &Path,
    snapshot: Option<&Snapshot>,
    source: &Path,
) -> Result<DiffReport, AppError> {
    build_report_selected(root, snapshot, Some(source), None)
}

fn build_report_selected(
    root: &Path,
    snapshot: Option<&Snapshot>,
    source: Option<&Path>,
    profile: Option<&str>,
) -> Result<DiffReport, AppError> {
    let source = match (source, profile) {
        (Some(_), Some(_)) => {
            return Err(invalid(
                "Provide either a source path or --profile, not both",
            ));
        }
        (Some(source), None) => source.to_path_buf(),
        (None, Some(profile)) => super::profiles::source(root, profile)?,
        (None, None) => return Err(invalid("Provide a source path or --profile")),
    };
    let source = comparison_source(root, &source)?;
    let current = scan(&source)?;
    let (snapshot, changes) = match snapshot {
        Some(snapshot) => (
            Some(snapshot.id.clone()),
            compare_entries(&snapshot.manifest.entries, &current),
        ),
        None => (None, Vec::new()),
    };
    Ok(DiffReport {
        snapshot,
        source: source.display().to_string(),
        changes,
    })
}

fn entry_kind(entry: &Entry) -> &'static str {
    match entry {
        Entry::Directory { .. } => "directory",
        Entry::File { .. } => "file",
    }
}

fn print_report(report: &DiffReport, json: bool) -> Result<(), AppError> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(report).map_err(|error| invalid(error.to_string()))?
        );
        return Ok(());
    }

    let Some(snapshot) = &report.snapshot else {
        println!("No snapshots available for {:?}", report.source);
        return Ok(());
    };
    if report.changes.is_empty() {
        println!("Snapshot {snapshot} matches {:?}", report.source);
        return Ok(());
    }

    println!(
        "Snapshot {snapshot} differs from {:?}: {} change(s)",
        report.source,
        report.changes.len()
    );
    for change in &report.changes {
        let entry = change.current.as_ref().or(change.previous.as_ref());
        let kind = entry.map(entry_kind).unwrap_or("unknown");
        let path = if change.path.is_empty() {
            "."
        } else {
            &change.path
        };
        println!("{:?} {kind} {path:?}", change.change);
    }
    Ok(())
}

pub fn diff_selected(
    path: &Path,
    id: &str,
    source: Option<&Path>,
    profile: Option<&str>,
    json: bool,
) -> Result<(), AppError> {
    let root = initialized(path)?;
    let snapshot = load(&root, id)?;
    let report = build_report_selected(&root, Some(&snapshot), source, profile)?;
    print_report(&report, json)
}

pub fn status_selected(
    path: &Path,
    source: Option<&Path>,
    profile: Option<&str>,
    json: bool,
) -> Result<(), AppError> {
    let root = initialized(path)?;
    let snapshots = history(&root)?;
    let report = build_report_selected(&root, snapshots.first(), source, profile)?;
    print_report(&report, json)
}

pub fn verify(path: &Path, id: &str) -> Result<(), AppError> {
    let root = initialized(path)?;
    let snapshot = load(&root, id)?;
    let verified = verify_loaded(&root, &snapshot)?;
    println!(
        "Snapshot {id} verified: manifest and {} unique objects passed SHA-256 checks",
        verified
    );
    Ok(())
}

/// Holds the local vault lock while a remote push reads immutable data.
pub(crate) struct RemoteExport {
    root: PathBuf,
    lock: Option<VaultLock>,
    pub manifest: Vec<u8>,
    pub objects: Vec<(String, u64)>,
}

impl RemoteExport {
    pub fn release(mut self) -> Result<(), AppError> {
        self.lock
            .take()
            .expect("remote export holds vault lock")
            .release()
    }

    pub fn open_object(&self, hash: &str, size: u64) -> Result<File, AppError> {
        let known = self
            .objects
            .binary_search_by_key(&hash, |(id, _)| id.as_str())
            .ok()
            .and_then(|index| self.objects.get(index))
            .is_some_and(|(_, bytes)| *bytes == size);
        if !known {
            return Err(invalid("Remote requested an object outside this snapshot"));
        }
        let path = object_path(&self.root, hash).join("data");
        io_at(File::open(&path), "open snapshot object", &path)
    }
}

pub(crate) fn remote_export(path: &Path, id: &str) -> Result<RemoteExport, AppError> {
    let root = initialized(path)?;
    let lock = VaultLock::acquire(&root)?;
    let snapshot = load(&root, id)?;
    verify_loaded(&root, &snapshot)?;
    let manifest_path = root
        .join(CONTROL)
        .join("snapshots")
        .join(id)
        .join("manifest.json");
    let manifest = io_at(
        fs::read(&manifest_path),
        "read snapshot manifest",
        &manifest_path,
    )?;
    let mut objects = BTreeMap::new();
    for entry in &snapshot.manifest.entries {
        if let Entry::File { sha256, size, .. } = entry {
            objects.insert(sha256.clone(), *size);
        }
    }
    Ok(RemoteExport {
        root,
        lock: Some(lock),
        manifest,
        objects: objects.into_iter().collect(),
    })
}

/// Holds the receiving vault lock until all referenced objects are verified.
pub(crate) struct RemoteImport {
    root: PathBuf,
    lock: Option<VaultLock>,
    scratch: Option<PathBuf>,
    id: String,
    manifest: Vec<u8>,
    references: Vec<(String, u64)>,
    missing: Vec<(String, u64)>,
}

impl RemoteImport {
    pub fn begin(path: &Path, id: &str, bytes: Vec<u8>) -> Result<Self, AppError> {
        if bytes.len() > MAX_MANIFEST_BYTES || !valid_id(id) || hex(&Sha256::digest(&bytes)) != id {
            return Err(invalid("Invalid remote snapshot ID or manifest size"));
        }
        let manifest: Manifest = serde_json::from_slice(&bytes)
            .map_err(|error| invalid(format!("Invalid remote snapshot manifest: {error}")))?;
        validate_manifest(&manifest)?;
        let root = initialized(path)?;
        let lock = VaultLock::acquire(&root)?;
        if exists(&root.join(CONTROL).join("snapshots").join(id))? {
            load(&root, id)?;
        }
        let mut references = BTreeMap::new();
        for entry in &manifest.entries {
            if let Entry::File { sha256, size, .. } = entry
                && let Some(previous) = references.insert(sha256.clone(), *size)
                && previous != *size
            {
                return Err(invalid(
                    "Remote snapshot references an object with conflicting sizes",
                ));
            }
        }
        let references: Vec<_> = references.into_iter().collect();
        let mut missing = Vec::new();
        for (hash, size) in &references {
            if exists(&object_path(&root, hash))? {
                verify_object(&root, hash, *size)?;
            } else {
                missing.push((hash.clone(), *size));
            }
        }
        if let Some(quota) = load_quota(&root)? {
            let manifest_exists = exists(&root.join(CONTROL).join("snapshots").join(id))?;
            let extra = missing.iter().try_fold(0u64, |sum, (_, size)| {
                sum.checked_add(*size)
                    .ok_or_else(|| invalid("Remote snapshot size overflow"))
            })?;
            let extra = extra
                .checked_add(if manifest_exists {
                    0
                } else {
                    bytes.len() as u64
                })
                .ok_or_else(|| invalid("Remote snapshot size overflow"))?;
            let current = stored_vault_bytes(&root)?;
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
        let scratch = create_temp_dir_sibling(&root.join("remote"))?;
        Ok(Self {
            root,
            lock: Some(lock),
            scratch: Some(scratch),
            id: id.into(),
            manifest: bytes,
            references,
            missing,
        })
    }

    pub fn missing(&self) -> &[(String, u64)] {
        &self.missing
    }

    pub fn receive_object(
        &self,
        hash: &str,
        size: u64,
        input: &mut impl Read,
    ) -> Result<(), AppError> {
        let expected = self
            .missing
            .binary_search_by_key(&hash, |(id, _)| id.as_str())
            .ok()
            .and_then(|index| self.missing.get(index))
            .is_some_and(|(_, bytes)| *bytes == size);
        if !expected {
            return Err(invalid("Unexpected remote object"));
        }
        let scratch = self
            .scratch
            .as_ref()
            .expect("active import has staging directory");
        let staged = scratch.join(hash);
        io_at(fs::create_dir(&staged), "stage remote object", &staged)?;
        let data = staged.join("data");
        let mut output = io_at(
            OpenOptions::new().write(true).create_new(true).open(&data),
            "create remote object",
            &data,
        )?;
        let written = io_at(
            std::io::copy(&mut input.take(size), &mut output),
            "receive remote object",
            &data,
        )?;
        if written != size {
            return Err(invalid(format!("Remote object {hash} ended early")));
        }
        io_at(output.sync_all(), "flush remote object", &data)?;
        drop(output);
        if hash_file(&data, None)? != (hash.into(), size) {
            return Err(invalid(format!(
                "Remote object {hash} failed SHA-256 verification"
            )));
        }
        publish(&staged, &object_path(&self.root, hash))?;
        verify_object(&self.root, hash, size)
    }

    pub fn commit(mut self) -> Result<String, AppError> {
        let result = (|| {
            for (hash, size) in &self.references {
                verify_object(&self.root, hash, *size)?;
            }
            save_manifest(&self.root, self.scratch.as_ref().unwrap(), &self.manifest)?;
            Ok(())
        })();
        let scratch = self.scratch.take().unwrap();
        let cleanup = io_at(
            fs::remove_dir_all(&scratch),
            "remove remote staging",
            &scratch,
        );
        let release = self.lock.take().unwrap().release();
        combine(combine(result, cleanup), release)?;
        Ok(self.id.clone())
    }
}

impl Drop for RemoteImport {
    fn drop(&mut self) {
        if let Some(scratch) = &self.scratch {
            let _ = fs::remove_dir_all(scratch);
        }
    }
}

fn destination(path: &Path) -> Result<PathBuf, AppError> {
    let path: PathBuf = path.components().collect();
    if exists(&path)? {
        return Err(invalid(format!(
            "Restore destination already exists and will not be overwritten: {path:?}"
        )));
    }
    let parent = path.parent().ok_or_else(|| {
        invalid("Restore destination must name a new directory below an existing directory")
    })?;
    require_directory(parent)?;
    let parent = io_at(
        fs::canonicalize(parent),
        "resolve restore destination parent",
        parent,
    )?;
    let name = path.file_name().ok_or_else(|| {
        invalid("Restore destination must name a new directory below an existing directory")
    })?;
    Ok(parent.join(name))
}

fn restore_file(root: &Path, destination: &Path, hash: &str, size: u64) -> Result<(), AppError> {
    verify_object(root, hash, size)?;
    let source = object_path(root, hash).join("data");
    let mut output = io_at(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(destination),
        "create restored file without overwriting",
        destination,
    )?;
    let captured = hash_file(&source, Some(&mut output))?;
    io_at(output.sync_all(), "flush restored file", destination)?;
    drop(output);
    if captured != (hash.into(), size) || hash_file(destination, None)? != captured {
        return Err(invalid(format!(
            "SHA-256 verification failed while restoring {destination:?}"
        )));
    }
    Ok(())
}

fn materialize(root: &Path, snapshot: &Snapshot, staged: &Path) -> Result<(), AppError> {
    for entry in &snapshot.manifest.entries {
        match entry {
            Entry::Directory { path } if path.is_empty() => {}
            Entry::Directory { path } => {
                let directory = staged.join(path);
                io_at(
                    fs::create_dir(&directory),
                    "create restored directory",
                    &directory,
                )?;
            }
            Entry::File { path, sha256, size } => {
                let file = if path.is_empty() {
                    staged.join(&snapshot.manifest.source_name)
                } else {
                    staged.join(path)
                };
                restore_file(root, &file, sha256, *size)?;
            }
        }
    }
    Ok(())
}

fn restore_staged(root: &Path, snapshot: &Snapshot, destination: &Path) -> Result<(), AppError> {
    let staged = create_temp_dir_sibling(destination)?;
    let result = (|| {
        materialize(root, snapshot, &staged)?;
        publish(&staged, destination)
    })();
    let cleanup = match fs::remove_dir_all(&staged) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => io_at(Err(error), "remove failed restore staging", &staged),
    };
    combine(result, cleanup)
}

/// Restore into a new directory only. The caller must explicitly select a safe
/// test or replacement directory; live saves are never overwritten implicitly.
pub fn restore(path: &Path, id: &str, target: &Path, dry_run: bool) -> Result<(), AppError> {
    let root = initialized(path)?;
    let destination = destination(target)?;
    if destination.starts_with(&root) {
        return Err(invalid("Restore destination must not be inside the vault"));
    }
    if dry_run {
        super::ensure_unlocked(&root)?;
        let snapshot = load(&root, id)?;
        verify_loaded(&root, &snapshot)?;
        let (files, bytes) = totals(&snapshot.manifest)?;
        println!(
            "[DRY-RUN] Would restore snapshot {id} to {destination:?}: {files} files, {bytes} bytes; no files written"
        );
        return Ok(());
    }
    let lock = VaultLock::acquire(&root)?;
    let result = (|| {
        initialized(&root)?;
        let snapshot = load(&root, id)?;
        verify_loaded(&root, &snapshot)?;
        // Check again immediately before publication in case another process
        // created the requested directory after the initial validation.
        if exists(&destination)? {
            return Err(invalid(format!(
                "Restore destination already exists and will not be overwritten: {destination:?}"
            )));
        }
        restore_staged(&root, &snapshot, &destination)
    })();
    combine(result, lock.release())?;
    let snapshot = load(&root, id)?;
    let (files, bytes) = totals(&snapshot.manifest)?;
    println!("Snapshot {id} restored to {destination:?}: {files} files, {bytes} bytes");
    Ok(())
}
