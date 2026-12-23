//! Keep partial plaintext private and publish only after authentication succeeds.
use crate::error::AppError;
use crate::file_module::ops::ensure_destination_absent;
use std::fs::{self, File};
use std::path::Path;

pub(super) fn open(path: &Path) -> Result<File, AppError> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(AppError::InvalidInput(format!(
            "Expected a regular file: {path:?}"
        )));
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(AppError::InvalidInput(
            "Input must be a regular file".into(),
        ));
    }
    Ok(file)
}

pub(super) fn parent(dest: &Path) -> Result<&Path, AppError> {
    ensure_destination_absent(dest)?;
    let dir = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if dest.file_name().is_none() || !fs::symlink_metadata(dir)?.is_dir() {
        return Err(AppError::InvalidInput(format!(
            "Invalid output path: {dest:?}"
        )));
    }
    Ok(dir)
}

pub(super) fn publish(
    dest: &Path,
    write: impl FnOnce(&mut File) -> Result<(), AppError>,
) -> Result<(), AppError> {
    // Keep the original handle open. NamedTempFile uses mode 0600 on Unix.
    let mut staged = tempfile::NamedTempFile::new_in(parent(dest)?)?;
    write(staged.as_file_mut())?;
    staged.as_file().sync_all()?;
    let path = staged.into_temp_path();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    crate::file_module::ops::move_no_replace(&path, dest)?;
    // Avoid a check-then-rename race on platforms without renameat_with.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    path.persist_noclobber(dest).map_err(|err| err.error)?;
    Ok(())
}
