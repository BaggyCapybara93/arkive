use std::fs;
use std::path::Path;

use super::storage::hash_file;
use super::{Entry, MAX_DEPTH, MAX_ENTRIES, component};
use crate::error::AppError;
use crate::vault::{invalid, io_at};

const MAX_SCAN_WORKERS: usize = 4;
const MIN_FILES_PER_SCAN_WORKER: usize = 4;

pub(super) fn scan(source: &Path) -> Result<Vec<Entry>, AppError> {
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

pub(super) fn ensure_unchanged(source: &Path, expected: &[Entry]) -> Result<(), AppError> {
    if scan(source)? != expected {
        return Err(invalid(
            "Save tree changed during snapshot; close the game and retry. No snapshot was published.",
        ));
    }
    Ok(())
}
