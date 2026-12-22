//! Named game-save profiles and their host-local source approvals.

mod bindings;
mod commands;
mod storage;
#[cfg(test)]
mod tests;

pub use commands::{add, list, remove};

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::AppError;
use crate::vault::{invalid, io_at};

const FORMAT: &str = "arkive-profile";
const VERSION: u32 = 1;
const MAX_PROFILE_BYTES: usize = 64 * 1024;
const MAX_NAME_BYTES: usize = 128;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    format: String,
    version: u32,
    pub name: String,
    pub source: PathBuf,
    pub created_at: DateTime<Utc>,
}

fn profile_name(name: &str) -> Result<(), AppError> {
    if name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || matches!(name, "." | "..")
        || name.contains(['/', '\\', ':', '\0'])
    {
        return Err(invalid(format!(
            "Profile names must be 1-{MAX_NAME_BYTES} bytes and cannot contain path separators: {name:?}"
        )));
    }
    Ok(())
}

fn source_path(root: &Path, source: &Path) -> Result<PathBuf, AppError> {
    let source: PathBuf = source.components().collect();
    let metadata = io_at(
        fs::symlink_metadata(&source),
        "inspect profile source",
        &source,
    )?;
    if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
        return Err(invalid(
            "Profile source must be a regular file or directory, not a symlink",
        ));
    }
    let source = io_at(fs::canonicalize(&source), "resolve profile source", &source)?;
    if source.starts_with(root) || root.starts_with(&source) {
        return Err(invalid("Profile source and vault must not overlap"));
    }
    Ok(source)
}

/// Resolve and validate a profile's current source path before capture or comparison.
pub(super) fn source(root: &Path, name: &str) -> Result<PathBuf, AppError> {
    let profile = storage::load(root, name)?;
    bindings::require_binding(root, name, &profile.source)?;
    source_path(root, &profile.source)
}
