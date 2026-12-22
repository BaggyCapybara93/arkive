use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::storage::{hex, publish, regular_file, valid_id, verify_object};
use super::{
    Entry, FORMAT, MAX_DEPTH, MAX_ENTRIES, MAX_MANIFEST_BYTES, Manifest, Snapshot, VERSION,
    component, initialized, label_check,
};
use crate::error::AppError;
use crate::vault::{self, CONTROL, exists, invalid, io_at, require_directory};

pub(super) fn totals(manifest: &Manifest) -> Result<(usize, u64), AppError> {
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

pub(super) fn validate_manifest(manifest: &Manifest) -> Result<(), AppError> {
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

pub(super) fn load(root: &Path, id: &str) -> Result<Snapshot, AppError> {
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

pub(super) fn encode_manifest(manifest: &Manifest) -> Result<Vec<u8>, AppError> {
    validate_manifest(manifest)?;
    let bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|error| invalid(format!("Could not encode snapshot: {error}")))?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(invalid("Snapshot manifest exceeds 16 MiB"));
    }
    Ok(bytes)
}

pub(super) fn save_manifest(root: &Path, scratch: &Path, bytes: &[u8]) -> Result<String, AppError> {
    let id = hex(&Sha256::digest(bytes));
    let destination = root.join(CONTROL).join("snapshots").join(&id);
    if exists(&destination)? {
        load(root, &id)?;
        return Ok(id);
    }
    let staged = scratch.join("snapshot");
    fs::create_dir(&staged)?;
    vault::write_new(&staged.join("manifest.json"), bytes)?;
    publish(&staged, &destination)?;
    load(root, &id)?;
    Ok(id)
}

pub(super) fn history(root: &Path) -> Result<Vec<Snapshot>, AppError> {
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

pub(super) fn verify_loaded(root: &Path, snapshot: &Snapshot) -> Result<usize, AppError> {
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
