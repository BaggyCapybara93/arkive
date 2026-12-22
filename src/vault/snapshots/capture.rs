use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;

use super::manifest::{encode_manifest, save_manifest, totals};
use super::quota::{enforce_quota, load_quota, quota_assessment, stored_vault_bytes};
use super::scan::{ensure_unchanged, scan};
use super::storage::{object_path, store_object, verify_object};
use super::{Entry, FORMAT, Manifest, Snapshot, VERSION, component, initialized, label_check};
use crate::error::AppError;
use crate::vault::{self, VaultLock, combine, exists, invalid, io_at};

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
        (None, Some(profile)) => vault::profiles::source(&root, profile)?,
        (None, None) => return Err(invalid("Provide a source path or --profile")),
    };
    if dry_run {
        vault::ensure_unlocked(&root)?;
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
        vault::with_scratch(&root, |scratch| {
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
