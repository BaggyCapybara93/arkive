//! Immutable, content-addressed snapshots. Only a published manifest is a snapshot.

mod capture;
mod diff;
mod maintenance;
mod manifest;
mod prune;
mod quota;
mod remote;
mod restore;
mod scan;
mod storage;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub use capture::create;
pub use capture::create_selected;
pub use diff::{diff_selected, status_selected};
pub use maintenance::{gc, health};
pub use manifest::{list, verify};
pub use prune::prune;
pub use quota::{quota_set, quota_show};
pub(crate) use remote::{RemoteExport, RemoteImport, remote_export};
pub use restore::restore;

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::AppError;
use crate::vault::{self, invalid};

const FORMAT: &str = "arkive-snapshot";
const VERSION: u32 = 1;
const MAX_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENTRIES: usize = 100_000;
const MAX_DEPTH: usize = 128;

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

fn initialized(path: &Path) -> Result<PathBuf, AppError> {
    let root = vault::root(path)?;
    if !vault::validate(&root)? {
        return Err(invalid(format!(
            "No vault at {root:?}; run vault init first"
        )));
    }
    Ok(root)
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
