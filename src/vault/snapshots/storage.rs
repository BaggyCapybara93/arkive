//! File hashing, immutable object storage, and staged directory publication.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::AppError;
use crate::vault::{CONTROL, exists, invalid, io_at, require_directory};

const SNAPSHOT_IO_BUFFER_BYTES: usize = 128 * 1024;

pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        result.push(DIGITS[(byte >> 4) as usize] as char);
        result.push(DIGITS[(byte & 15) as usize] as char);
    }
    result
}

pub(super) fn regular_file(path: &Path) -> Result<fs::Metadata, AppError> {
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
pub(super) fn hash_file(
    path: &Path,
    mut output: Option<&mut File>,
) -> Result<(String, u64), AppError> {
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

pub(super) fn object_path(root: &Path, hash: &str) -> PathBuf {
    root.join(CONTROL).join("objects").join(hash)
}

pub(super) fn verify_object(root: &Path, hash: &str, size: u64) -> Result<(), AppError> {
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
pub(super) fn publish(staged: &Path, destination: &Path) -> Result<(), AppError> {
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

pub(super) fn store_object(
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::vault::snapshots::tests::setup;

    #[test]
    fn snapshot_open_rejects_final_component_symlink() {
        use std::os::unix::fs::symlink;
        let (_temp, _vault, saves) = setup("snapshot-open-symlink");
        let source = saves.join("save");
        let link = saves.join("link");
        fs::write(&source, b"save").unwrap();
        symlink(&source, &link).unwrap();
        assert!(open_snapshot_file(&link).is_err());
        assert_eq!(hash_file(&source, None).unwrap().1, 4);
    }
}
