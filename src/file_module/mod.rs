pub mod cleanup;
pub mod compress;
pub mod copy;
pub mod dedup;
pub mod deploy;
pub mod error;
pub mod ignore;
pub mod manager;
pub mod metadata;
pub mod ops;
pub mod organize;
pub mod remove;
pub mod rename;
pub mod trash;

use std::path::Path;
use std::path::PathBuf;

/// Add timestamp to the front of a path
pub fn add_timestamp_to_path(path: &Path) -> Result<PathBuf, FileManagerError> {
    let timestamp = chrono::Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let file = path
        .file_name()
        .ok_or_else(|| FileManagerError::InvalidInput("Missing destination filename".into()))?;
    let mut name = std::ffi::OsString::from(format!("{timestamp}_"));
    name.push(file);
    Ok(path.with_file_name(name))
}

pub use error::FileManagerError;
pub use manager::FileManager;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamped_paths_keep_their_parent() {
        for path in [Path::new("save.tar.gz"), Path::new("backups/save.tar.gz")] {
            let stamped = add_timestamp_to_path(path).unwrap();
            assert_eq!(stamped.parent(), path.parent());
            assert!(
                stamped
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .ends_with("_save.tar.gz")
            );
        }
    }
}
