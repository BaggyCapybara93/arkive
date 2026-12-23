use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use bzip2::read::BzDecoder;
use chrono::{DateTime, Utc};
use flate2::read::GzDecoder;
use lz4_flex::frame::FrameDecoder;
use serde::{Deserialize, Serialize};
use xz2::read::XzDecoder;
use xz2::stream::Stream as XzStream;

use crate::file_module::compress::{ArchiveFormat, CompressionMethod};
use crate::file_module::copy::copy_dir_recursive;
use crate::file_module::error::FileManagerError;
use crate::file_module::manager::FileManager;
use crate::file_module::ops::{
    create_temp_dir_sibling, create_temp_file_sibling, restore_displaced_after_failed_install,
};
use crate::settings::Settings;

mod seven_zip;
mod standalone;

const MAX_ARCHIVE_ENTRIES: u64 = 100_000;
const MAX_ARCHIVE_FILE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MAX_ARCHIVE_TOTAL_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_ARCHIVE_PATH_BYTES: usize = 4 * 1024;
const MAX_ARCHIVE_PATH_DEPTH: usize = 128;
const MAX_XZ_DECODER_MEMORY_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy)]
struct ArchiveLimits {
    entries: u64,
    file_bytes: u64,
    total_bytes: u64,
    path_bytes: usize,
    path_depth: usize,
}

const ARCHIVE_LIMITS: ArchiveLimits = ArchiveLimits {
    entries: MAX_ARCHIVE_ENTRIES,
    file_bytes: MAX_ARCHIVE_FILE_BYTES,
    total_bytes: MAX_ARCHIVE_TOTAL_BYTES,
    path_bytes: MAX_ARCHIVE_PATH_BYTES,
    path_depth: MAX_ARCHIVE_PATH_DEPTH,
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BackupKind {
    Copy,
    Move,
    Compress,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct DeploymentManifest {
    version: u8,
    kind: BackupKind,
    original_path: PathBuf,
    backup_path: PathBuf,
    compression_method: Option<CompressionMethod>,
    #[serde(default)]
    archive_format: ArchiveFormat,
    #[serde(default)]
    ignore_rules: Vec<String>,
    #[serde(default)]
    partial_move: bool,
    #[serde(with = "chrono::serde::ts_seconds")]
    created_at: DateTime<Utc>,
}

pub fn manifest_path(backup: &Path) -> Result<PathBuf, FileManagerError> {
    let name = backup
        .file_name()
        .ok_or_else(|| FileManagerError::InvalidInput("Backup path has no file name".into()))?;
    let mut manifest_name = name.to_os_string();
    manifest_name.push(".arkive.json");
    Ok(backup.with_file_name(manifest_name))
}

#[cfg(test)]
pub fn save_manifest(
    source: &Path,
    backup: &Path,
    kind: BackupKind,
    compression_method: Option<CompressionMethod>,
) -> Result<PathBuf, FileManagerError> {
    save_manifest_with_ignores(source, backup, kind, compression_method, &[], false)
}

pub fn save_manifest_with_ignores(
    source: &Path,
    backup: &Path,
    kind: BackupKind,
    compression_method: Option<CompressionMethod>,
    ignore_rules: &[String],
    partial_move: bool,
) -> Result<PathBuf, FileManagerError> {
    save_manifest_with_format(
        source,
        backup,
        kind,
        compression_method,
        ArchiveFormat::Tar,
        ignore_rules,
        partial_move,
    )
}

pub fn save_compressed_manifest_with_ignores(
    source: &Path,
    backup: &Path,
    compression_method: Option<CompressionMethod>,
    archive_format: ArchiveFormat,
    ignore_rules: &[String],
) -> Result<PathBuf, FileManagerError> {
    save_manifest_with_format(
        source,
        backup,
        BackupKind::Compress,
        compression_method,
        archive_format,
        ignore_rules,
        false,
    )
}

fn save_manifest_with_format(
    source: &Path,
    backup: &Path,
    kind: BackupKind,
    compression_method: Option<CompressionMethod>,
    archive_format: ArchiveFormat,
    ignore_rules: &[String],
    partial_move: bool,
) -> Result<PathBuf, FileManagerError> {
    let original_path = source.to_path_buf();
    let backup_path = fs::canonicalize(backup)?;
    let manifest = DeploymentManifest {
        version: 1,
        kind,
        original_path,
        backup_path,
        compression_method,
        archive_format,
        ignore_rules: ignore_rules.to_vec(),
        partial_move,
        created_at: Utc::now(),
    };
    let path = manifest_path(backup)?;
    let data = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| FileManagerError::InvalidInput(error.to_string()))?;
    fs::write(&path, data)?;
    Ok(path)
}

pub fn deploy(
    backup: &Path,
    destination: Option<&Path>,
    force: bool,
    use_recorded_destination: bool,
    settings: &Settings,
) -> Result<PathBuf, FileManagerError> {
    let manifest_file = manifest_path(backup)?;
    let data = fs::read(&manifest_file).map_err(|error| {
        FileManagerError::InvalidInput(format!(
            "Could not read deployment metadata {:?}: {error}",
            manifest_file
        ))
    })?;
    let manifest: DeploymentManifest = serde_json::from_slice(&data).map_err(|error| {
        FileManagerError::InvalidInput(format!("Invalid deployment metadata: {error}"))
    })?;

    if manifest.version != 1 {
        return Err(FileManagerError::InvalidInput(format!(
            "Unsupported deployment metadata version: {}",
            manifest.version
        )));
    }

    let target = match destination {
        Some(destination) => destination.to_path_buf(),
        None if use_recorded_destination => manifest.original_path,
        None => {
            return Err(FileManagerError::InvalidInput(
                "Provide --destination or --use-recorded-destination to authorize the restore target"
                    .into(),
            ));
        }
    };

    let can_merge_partial_move = manifest.partial_move
        && matches!(manifest.kind, BackupKind::Move)
        && target.is_dir()
        && backup.is_dir();

    let target_is_occupied = target_is_occupied(&target)?;

    if target_is_occupied && !force {
        return Err(FileManagerError::InvalidInput(format!(
            "Restore destination {:?} already exists; use --force to replace it",
            target
        )));
    }

    if settings.dry_run {
        println!("[DRY-RUN] Would deploy {:?} to {:?}", backup, target);
        return Ok(target);
    }

    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }

    match manifest.kind {
        BackupKind::Copy | BackupKind::Move => {
            if force && target_is_occupied && can_merge_partial_move {
                // A partial move intentionally merges the backed-up subset into
                // the existing source tree. `copy_dir_recursive` stages the
                // complete merged result before replacing the destination.
                restore_copy(backup, &target)?;
            } else {
                let staged = stage_copy(backup, &target)?;
                let result = publish_staged(&staged, &target, force);
                if result.is_err() {
                    let _ = remove_staged(&staged);
                }
                result?;
            }
        }
        BackupKind::Compress => match manifest.archive_format {
            ArchiveFormat::Tar | ArchiveFormat::Standalone => {
                let method = manifest.compression_method.ok_or_else(|| {
                    FileManagerError::InvalidInput(
                        "Compression method missing from metadata".into(),
                    )
                })?;
                if manifest.archive_format == ArchiveFormat::Standalone {
                    standalone::restore(backup, &target, method, force)?;
                } else {
                    restore_archive(backup, &target, method, force)?;
                }
            }
            ArchiveFormat::Zip => restore_container(
                backup,
                &target,
                RestoreMode::Deploy { force },
                extract_zip_file,
            )?,
            ArchiveFormat::SevenZip => restore_container(
                backup,
                &target,
                RestoreMode::Deploy { force },
                seven_zip::extract,
            )?,
        },
    }

    if settings.verbose {
        println!("Deployed {:?} to {:?}", backup, target);
    }
    Ok(target)
}

fn target_is_occupied(path: &Path) -> Result<bool, FileManagerError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn restore_copy(backup: &Path, target: &Path) -> Result<(), FileManagerError> {
    if backup.is_dir() {
        copy_dir_recursive(backup, target, None)
    } else if backup.is_file() {
        fs::copy(backup, target)?;
        Ok(())
    } else {
        Err(FileManagerError::InvalidInput(format!(
            "Backup does not exist: {:?}",
            backup
        )))
    }
}

/// Build a complete deployment beside its final destination before touching
/// that destination. This keeps failed reads and copies from damaging a
/// previous restore.
fn stage_copy(backup: &Path, target: &Path) -> Result<PathBuf, FileManagerError> {
    let metadata = fs::symlink_metadata(backup)?;
    if metadata.file_type().is_symlink() {
        return Err(FileManagerError::InvalidInput(format!(
            "Backup must not be a symlink: {backup:?}"
        )));
    }

    if metadata.is_dir() {
        let staged = create_temp_dir_sibling(target)?;
        let result = copy_dir_recursive(backup, &staged, None);
        if result.is_err() {
            let _ = fs::remove_dir_all(&staged);
        }
        result.map(|()| staged)
    } else if metadata.is_file() {
        let staged = create_temp_file_sibling(target)?;
        let result = fs::copy(backup, &staged).map(|_| ());
        if result.is_err() {
            let _ = fs::remove_file(&staged);
        }
        result.map_err(Into::into).map(|()| staged)
    } else {
        Err(FileManagerError::InvalidInput(format!(
            "Backup does not exist or is not a regular file/directory: {backup:?}"
        )))
    }
}

/// Publish a staged file or directory. Without `--force`, every creation is
/// no-clobber, including a destination that appears after the initial CLI
/// validation. With `--force`, keep the displaced entry until the staged
/// replacement is installed so a failed final rename can be rolled back.
fn publish_staged(staged: &Path, target: &Path, force: bool) -> Result<(), FileManagerError> {
    if target_is_occupied(target)? {
        if !force {
            return Err(FileManagerError::InvalidInput(format!(
                "Restore destination {target:?} appeared while preparing deployment; refusing to overwrite it"
            )));
        }
        return replace_staged(staged, target);
    }

    if force {
        // `--force` explicitly authorizes replacing a target that appears
        // between this check and the final rename.
        return match fs::rename(staged, target) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                replace_staged(staged, target)
            }
            Err(error) => Err(error.into()),
        };
    }

    publish_new(staged, target)
}

fn publish_new(staged: &Path, target: &Path) -> Result<(), FileManagerError> {
    let metadata = fs::symlink_metadata(staged)?;
    if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
        return Err(FileManagerError::InvalidInput(format!(
            "Staged deployment is not a regular file or directory: {staged:?}"
        )));
    }

    if metadata.is_file() {
        install_file_no_clobber(staged, target)
    } else {
        // `create_dir` is an exclusive reservation: a late creator cannot be
        // overwritten by the directory deployment.
        fs::create_dir(target)?;
        let result = move_directory_contents_no_clobber(staged, target);
        if result.is_ok() {
            fs::remove_dir(staged)?;
        } else {
            // This directory was exclusively created by this operation, so it
            // is safe to clean up a partial deployment on failure.
            let _ = fs::remove_dir_all(target);
        }
        result
    }
}

fn install_file_no_clobber(staged: &Path, target: &Path) -> Result<(), FileManagerError> {
    match fs::hard_link(staged, target) {
        Ok(()) => {
            fs::remove_file(staged)?;
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Err(FileManagerError::InvalidInput(format!(
                "Restore destination {target:?} appeared while preparing deployment; refusing to overwrite it"
            )))
        }
        // SMB/NFS and some Windows filesystems do not permit hard links. An
        // exclusive create retains the no-clobber guarantee on those shares.
        Err(_) => copy_file_no_clobber(staged, target),
    }
}

fn copy_file_no_clobber(source: &Path, target: &Path) -> Result<(), FileManagerError> {
    let mut output = match OpenOptions::new().write(true).create_new(true).open(target) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Err(FileManagerError::InvalidInput(format!(
                "Restore destination {target:?} appeared while preparing deployment; refusing to overwrite it"
            )));
        }
        Err(error) => return Err(error.into()),
    };
    let result: Result<(), io::Error> = (|| {
        let mut input = fs::File::open(source)?;
        io::copy(&mut input, &mut output)?;
        output.sync_all()?;
        Ok(())
    })();
    drop(output);
    if result.is_ok() {
        fs::remove_file(source)?;
    } else {
        let _ = fs::remove_file(target);
    }
    result.map_err(Into::into)
}

fn move_directory_contents_no_clobber(
    source: &Path,
    target: &Path,
) -> Result<(), FileManagerError> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        let metadata = fs::symlink_metadata(&source_path)?;
        if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
            return Err(FileManagerError::InvalidInput(format!(
                "Staged deployment contains an unsupported entry: {source_path:?}"
            )));
        }
        if metadata.is_dir() {
            fs::create_dir(&target_path)?;
            move_directory_contents_no_clobber(&source_path, &target_path)?;
            fs::remove_dir(&source_path)?;
        } else {
            install_file_no_clobber(&source_path, &target_path)?;
        }
    }
    Ok(())
}

fn replace_staged(staged: &Path, target: &Path) -> Result<(), FileManagerError> {
    let displaced = create_temp_dir_sibling(target)?;
    fs::remove_dir(&displaced)?;
    fs::rename(target, &displaced)?;

    match fs::rename(staged, target) {
        Ok(()) => {
            let _ = remove_staged(&displaced);
            Ok(())
        }
        Err(error) => Err(restore_displaced_after_failed_install(
            &displaced,
            target,
            "publish staged deployment",
            error,
        )),
    }
}

/// Extract an archive entry-by-entry so its advertised expansion cannot consume
/// unbounded storage before deployment reaches its publish step. The tar crate
/// still owns traversal and link-target validation during `unpack_in`.
fn extract_archive_limited<R: Read>(
    reader: R,
    staging: &Path,
    limits: ArchiveLimits,
) -> Result<(), FileManagerError> {
    extract_tar_with_policy(reader, staging, limits, false)
}

fn extract_tar_with_policy<R: Read>(
    reader: R,
    staging: &Path,
    limits: ArchiveLimits,
    strict: bool,
) -> Result<(), FileManagerError> {
    let mut archive = tar::Archive::new(reader);
    let mut entries = 0u64;
    let mut total_bytes = 0u64;
    let mut paths = HashSet::new();

    for entry in archive.entries()? {
        let mut entry = entry?;
        entries = entries
            .checked_add(1)
            .ok_or_else(|| FileManagerError::InvalidInput("Archive entry count overflow".into()))?;
        if entries > limits.entries {
            return Err(FileManagerError::InvalidInput(format!(
                "Archive exceeds the {} entry limit",
                limits.entries
            )));
        }

        let path = entry.path()?.into_owned();
        validate_archive_path(&path, limits)?;
        if strict {
            let entry_type = entry.header().entry_type();
            // tar validates GNU sparse maps and exposes the expanded length
            // through entry.size(), so holes count against both limits below.
            if !entry_type.is_file() && !entry_type.is_dir() && !entry_type.is_gnu_sparse() {
                return Err(FileManagerError::InvalidInput(format!(
                    "Unsupported tar entry type at {path:?}"
                )));
            }
            if !paths.insert(path.clone()) {
                return Err(FileManagerError::InvalidInput(format!(
                    "Tar archive contains a duplicate entry path: {path:?}"
                )));
            }
        }
        if entry.header().entry_type().is_symlink() {
            return Err(FileManagerError::InvalidInput(format!(
                "Tar archive entry is a symbolic link: {path:?}"
            )));
        }
        let size = entry.size();
        if size > limits.file_bytes {
            return Err(FileManagerError::InvalidInput(format!(
                "Archive entry {path:?} exceeds the {} byte per-file limit",
                limits.file_bytes
            )));
        }
        total_bytes = total_bytes.checked_add(size).ok_or_else(|| {
            FileManagerError::InvalidInput("Archive expanded byte total overflow".into())
        })?;
        if total_bytes > limits.total_bytes {
            return Err(FileManagerError::InvalidInput(format!(
                "Archive exceeds the {} byte expanded-size limit",
                limits.total_bytes
            )));
        }

        if strict {
            let output = staging.join(&path);
            if entry.header().entry_type().is_dir() {
                if size != 0 {
                    return Err(FileManagerError::InvalidInput(format!(
                        "Tar directory entry has unexpected data: {path:?}"
                    )));
                }
                fs::create_dir_all(&output)?;
            } else {
                if let Some(parent) = output.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&output)?;
                let copied = io::copy(&mut entry.by_ref().take(size.saturating_add(1)), &mut file)?;
                if copied != size {
                    return Err(FileManagerError::InvalidInput(format!(
                        "Tar archive entry size does not match its data: {path:?}"
                    )));
                }
            }
        } else {
            // Restores do not need archive ownership, mode, or timestamp metadata.
            entry.set_preserve_permissions(false);
            entry.set_preserve_mtime(false);
            entry.unpack_in(staging)?;
        }
    }
    if strict {
        // Consume the decoder through its trailer so truncated streams and
        // checksums are checked. Bound trailing output after the tar end marker.
        const MAX_TRAILING_BYTES: u64 = 1024 * 1024;
        let mut trailing = archive.into_inner().take(MAX_TRAILING_BYTES + 1);
        if io::copy(&mut trailing, &mut io::sink())? > MAX_TRAILING_BYTES {
            return Err(FileManagerError::InvalidInput(
                "Archive has excessive trailing data".into(),
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ExtractFormat {
    Tar(Option<CompressionMethod>),
    Zip,
    SevenZip,
    Standalone(CompressionMethod),
}

fn infer_extract_format(path: &Path) -> Result<ExtractFormat, FileManagerError> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let format = if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        ExtractFormat::Tar(Some(CompressionMethod::Gzip))
    } else if name.ends_with(".tar.zst") || name.ends_with(".tzst") {
        ExtractFormat::Tar(Some(CompressionMethod::Zstd))
    } else if name.ends_with(".tar.lz4") {
        ExtractFormat::Tar(Some(CompressionMethod::Lz4))
    } else if name.ends_with(".tar.xz") {
        ExtractFormat::Tar(Some(CompressionMethod::Xz))
    } else if name.ends_with(".tar.bz2") || name.ends_with(".tbz") || name.ends_with(".tbz2") {
        ExtractFormat::Tar(Some(CompressionMethod::Bzip2))
    } else if name.ends_with(".tar") {
        ExtractFormat::Tar(None)
    } else if name.ends_with(".zip") {
        ExtractFormat::Zip
    } else if name.ends_with(".7z") {
        ExtractFormat::SevenZip
    } else if let Some(method) = super::compress::standalone_method(path) {
        ExtractFormat::Standalone(method)
    } else {
        return Err(FileManagerError::InvalidInput(format!(
            "Unsupported archive extension: {path:?}"
        )));
    };
    Ok(format)
}

/// Extract an archive to a new directory or decompress a stream to a new file.
pub fn extract(archive: &Path, target: &Path, settings: &Settings) -> Result<(), FileManagerError> {
    let _guard = FileManager::acquire_paths([archive, target]);
    let format = infer_extract_format(archive)?;
    let source = fs::symlink_metadata(archive)?;
    if !source.is_file() || source.file_type().is_symlink() {
        return Err(FileManagerError::InvalidInput(format!(
            "Archive must be a regular file: {archive:?}"
        )));
    }
    if target.file_name().is_none() || target_is_occupied(target)? {
        return Err(FileManagerError::InvalidInput(format!(
            "Extraction destination must not exist: {target:?}"
        )));
    }
    if settings.dry_run {
        println!("[DRY-RUN] Would extract {archive:?} to {target:?}");
        return Ok(());
    }
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    match format {
        ExtractFormat::Standalone(method) => standalone::restore(archive, target, method, false)?,
        ExtractFormat::Zip => {
            restore_container(archive, target, RestoreMode::Extract, extract_zip_file)?
        }
        ExtractFormat::SevenZip => {
            restore_container(archive, target, RestoreMode::Extract, seven_zip::extract)?
        }
        ExtractFormat::Tar(method) => restore_container(
            archive,
            target,
            RestoreMode::Extract,
            |file, staging, limits| {
                let reader: Box<dyn Read> = match method {
                    None => Box::new(file),
                    Some(CompressionMethod::Gzip) => Box::new(GzDecoder::new(file)),
                    Some(CompressionMethod::Zstd) => {
                        let mut decoder = zstd::Decoder::new(file)?;
                        decoder.window_log_max(28)?;
                        Box::new(decoder)
                    }
                    Some(CompressionMethod::Lz4) => Box::new(FrameDecoder::new(file)),
                    Some(CompressionMethod::Xz) => {
                        let stream = XzStream::new_stream_decoder(MAX_XZ_DECODER_MEMORY_BYTES, 0)
                            .map_err(|e| {
                            FileManagerError::InvalidInput(format!(
                                "Could not initialize memory-limited XZ decoder: {e}"
                            ))
                        })?;
                        Box::new(XzDecoder::new_stream(file, stream))
                    }
                    Some(CompressionMethod::Bzip2) => Box::new(BzDecoder::new(file)),
                };
                extract_tar_with_policy(reader, staging, limits, true)
            },
        )?,
    }
    if settings.verbose {
        println!("Extracted {archive:?} to {target:?}");
    }
    Ok(())
}

fn validate_archive_path(path: &Path, limits: ArchiveLimits) -> Result<(), FileManagerError> {
    let path_bytes = path.as_os_str().to_string_lossy().len();
    if path_bytes == 0 || path_bytes > limits.path_bytes {
        return Err(FileManagerError::InvalidInput(format!(
            "Archive path {path:?} is empty or exceeds the {} byte limit",
            limits.path_bytes
        )));
    }

    let mut depth = 0usize;
    for component in path.components() {
        match component {
            std::path::Component::Normal(_) => {
                depth = depth.checked_add(1).ok_or_else(|| {
                    FileManagerError::InvalidInput("Archive path depth overflow".into())
                })?;
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                return Err(FileManagerError::InvalidInput(format!(
                    "Archive path is not a relative descendant: {path:?}"
                )));
            }
        }
    }
    if depth > limits.path_depth {
        return Err(FileManagerError::InvalidInput(format!(
            "Archive path {path:?} exceeds the {} component depth limit",
            limits.path_depth
        )));
    }
    Ok(())
}

fn restore_archive(
    backup: &Path,
    target: &Path,
    method: CompressionMethod,
    force: bool,
) -> Result<(), FileManagerError> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let staging = parent.join(format!(
        ".arkive-deploy-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    fs::create_dir(&staging)?;

    let result = (|| {
        let file = fs::File::open(backup)?;
        match method {
            CompressionMethod::Gzip => {
                extract_archive_limited(GzDecoder::new(file), &staging, ARCHIVE_LIMITS)?
            }
            CompressionMethod::Zstd => {
                let decoder = zstd::Decoder::new(file)?;
                extract_archive_limited(decoder, &staging, ARCHIVE_LIMITS)?;
            }
            CompressionMethod::Lz4 => {
                extract_archive_limited(FrameDecoder::new(file), &staging, ARCHIVE_LIMITS)?;
            }
            CompressionMethod::Xz => {
                let stream = XzStream::new_stream_decoder(MAX_XZ_DECODER_MEMORY_BYTES, 0).map_err(
                    |error| {
                        FileManagerError::InvalidInput(format!(
                            "Could not initialize memory-limited XZ decoder: {error}"
                        ))
                    },
                )?;
                extract_archive_limited(
                    XzDecoder::new_stream(file, stream),
                    &staging,
                    ARCHIVE_LIMITS,
                )?;
            }
            CompressionMethod::Bzip2 => {
                extract_archive_limited(BzDecoder::new(file), &staging, ARCHIVE_LIMITS)?;
            }
        }

        let mut entries = fs::read_dir(&staging)?;
        let root = entries
            .next()
            .transpose()?
            .ok_or_else(|| FileManagerError::InvalidInput("Archive is empty".into()))?
            .path();
        if entries.next().is_some() {
            return Err(FileManagerError::InvalidInput(
                "Archive metadata expected exactly one top-level item".into(),
            ));
        }
        // Do not replace an existing deployment until the archive has been
        // opened and extracted successfully. `publish_staged` also refuses a
        // target that appeared during extraction unless --force was supplied.
        publish_staged(&root, target, force)
    })();

    let _ = fs::remove_dir_all(&staging);
    result
}

fn zip_error(error: zip::result::ZipError) -> FileManagerError {
    FileManagerError::InvalidInput(format!("ZIP archive error: {error}"))
}

fn extract_zip_file(
    file: fs::File,
    staging: &Path,
    limits: ArchiveLimits,
) -> Result<(), FileManagerError> {
    let mut archive = zip::ZipArchive::new(file).map_err(zip_error)?;
    extract_zip_limited(&mut archive, staging, limits)
}

fn extract_zip_limited(
    archive: &mut zip::ZipArchive<fs::File>,
    staging: &Path,
    limits: ArchiveLimits,
) -> Result<(), FileManagerError> {
    let entries = u64::try_from(archive.len())
        .map_err(|_| FileManagerError::InvalidInput("ZIP entry count overflow".into()))?;
    if entries > limits.entries {
        return Err(FileManagerError::InvalidInput(format!(
            "ZIP archive exceeds the {} entry limit",
            limits.entries
        )));
    }
    if archive.has_overlapping_files().map_err(zip_error)? {
        return Err(FileManagerError::InvalidInput(
            "ZIP archive contains overlapping compressed entries".into(),
        ));
    }
    if let Some(total) = archive.decompressed_size()
        && total > u128::from(limits.total_bytes)
    {
        return Err(FileManagerError::InvalidInput(format!(
            "ZIP archive exceeds the {} byte expanded-size limit",
            limits.total_bytes
        )));
    }

    let mut total_bytes = 0u64;
    let mut paths = HashSet::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(zip_error)?;
        if entry.encrypted() {
            return Err(FileManagerError::InvalidInput(
                "Encrypted ZIP entries are not supported".into(),
            ));
        }
        match entry.compression() {
            zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated => {}
            method => {
                return Err(FileManagerError::InvalidInput(format!(
                    "Unsupported ZIP compression method: {method:?}"
                )));
            }
        }
        if entry.is_symlink() {
            return Err(FileManagerError::InvalidInput(format!(
                "ZIP archive entry is a symbolic link: {:?}",
                entry.name()
            )));
        }
        if !entry.is_dir() && !entry.is_file() {
            return Err(FileManagerError::InvalidInput(format!(
                "ZIP archive entry is not a regular file or directory: {:?}",
                entry.name()
            )));
        }
        if entry.name_raw().len() > limits.path_bytes {
            return Err(FileManagerError::InvalidInput(format!(
                "ZIP archive path exceeds the {} byte limit",
                limits.path_bytes
            )));
        }
        if entry.name().contains('\\') {
            return Err(FileManagerError::InvalidInput(format!(
                "ZIP archive path must use forward slashes: {:?}",
                entry.name()
            )));
        }

        let path = entry.enclosed_name().ok_or_else(|| {
            FileManagerError::InvalidInput(format!(
                "ZIP archive entry has an unsafe path: {:?}",
                entry.name()
            ))
        })?;
        validate_archive_path(&path, limits)?;
        if !paths.insert(path.clone()) {
            return Err(FileManagerError::InvalidInput(format!(
                "ZIP archive contains a duplicate entry path: {path:?}"
            )));
        }

        let size = entry.size();
        if size > limits.file_bytes {
            return Err(FileManagerError::InvalidInput(format!(
                "ZIP archive entry {path:?} exceeds the {} byte per-file limit",
                limits.file_bytes
            )));
        }
        total_bytes = total_bytes.checked_add(size).ok_or_else(|| {
            FileManagerError::InvalidInput("ZIP expanded byte total overflow".into())
        })?;
        if total_bytes > limits.total_bytes {
            return Err(FileManagerError::InvalidInput(format!(
                "ZIP archive exceeds the {} byte expanded-size limit",
                limits.total_bytes
            )));
        }

        let output = staging.join(&path);
        if entry.is_dir() {
            if size != 0 {
                return Err(FileManagerError::InvalidInput(format!(
                    "ZIP directory entry has unexpected data: {path:?}"
                )));
            }
            fs::create_dir_all(&output)?;
            continue;
        }

        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut output_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&output)?;
        let copied = io::copy(
            &mut entry.by_ref().take(size.saturating_add(1)),
            &mut output_file,
        )?;
        if copied != size {
            return Err(FileManagerError::InvalidInput(format!(
                "ZIP archive entry size does not match its data: {path:?}"
            )));
        }
    }
    Ok(())
}

enum RestoreMode {
    Extract,
    Deploy { force: bool },
}

fn restore_container(
    backup: &Path,
    target: &Path,
    mode: RestoreMode,
    unpack: impl FnOnce(fs::File, &Path, ArchiveLimits) -> Result<(), FileManagerError>,
) -> Result<(), FileManagerError> {
    let staging = create_temp_dir_sibling(target)?;
    let result = (|| {
        unpack(fs::File::open(backup)?, &staging, ARCHIVE_LIMITS)?;
        // Plain extraction publishes the whole directory. A deployment renames
        // the single original root to the authorized destination.
        let RestoreMode::Deploy { force } = mode else {
            return publish_staged(&staging, target, false);
        };

        let mut entries = fs::read_dir(&staging)?;
        let root = entries
            .next()
            .transpose()?
            .ok_or_else(|| FileManagerError::InvalidInput("Archive is empty".into()))?
            .path();
        if entries.next().is_some() {
            return Err(FileManagerError::InvalidInput(
                "Archive metadata expected exactly one top-level item".into(),
            ));
        }
        publish_staged(&root, target, force)
    })();

    if result.is_err() || matches!(mode, RestoreMode::Deploy { .. }) {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

fn remove_staged(path: &Path) -> Result<(), FileManagerError> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ArchiveLimits, BackupKind, DeploymentManifest, deploy, extract, extract_archive_limited,
        publish_new, publish_staged, replace_staged, save_compressed_manifest_with_ignores,
        save_manifest, save_manifest_with_ignores,
    };
    use crate::settings::Settings;
    use crate::test::TestDir;
    use crate::{
        file_module::FileManager,
        file_module::compress::{ArchiveFormat, CompressionMethod},
    };
    use flate2::Compression;
    use flate2::read::GzDecoder;
    use flate2::write::GzEncoder;
    use std::fs;
    #[cfg(unix)]
    use std::io;
    use std::io::{Cursor, Write};
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    #[test]
    fn failed_forced_publish_restores_existing_target() {
        let temp = TestDir::new("deploy-failed-install-restore");
        let target = temp.path().join("target");
        let missing_staged = temp.path().join("missing-staged");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep.txt"), b"original").unwrap();

        let error = replace_staged(&missing_staged, &target).unwrap_err();

        assert!(matches!(error, crate::file_module::FileManagerError::Io(_)));
        assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"original");
    }

    fn gzip_archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut archive = tar::Builder::new(encoder);
        for (path, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o600);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            archive
                .append_data(&mut header, path, Cursor::new(*data))
                .unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn standalone_extract_supports_all_archive_formats_without_metadata() {
        let temp = TestDir::new("extract-formats");
        let source = temp.path().join("saves");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("save.dat"), b"save").unwrap();
        for (suffix, method) in [
            ("tar.gz", CompressionMethod::Gzip),
            ("tar.zst", CompressionMethod::Zstd),
            ("tar.lz4", CompressionMethod::Lz4),
            ("tar.xz", CompressionMethod::Xz),
            ("tar.bz2", CompressionMethod::Bzip2),
        ] {
            let archive = temp.path().join(format!("archive.{suffix}"));
            let target = temp.path().join(format!("out-{suffix}"));
            FileManager::new(&source, &archive, &Settings::default())
                .compress_path(method, false)
                .unwrap();
            extract(&archive, &target, &Settings::default()).unwrap();
            assert_eq!(fs::read(target.join("saves/save.dat")).unwrap(), b"save");
        }
        let zip = temp.path().join("archive.zip");
        FileManager::new(&source, &zip, &Settings::default())
            .compress_zip_path(false)
            .unwrap();
        let target = temp.path().join("out-zip");
        extract(&zip, &target, &Settings::default()).unwrap();
        assert_eq!(fs::read(target.join("saves/save.dat")).unwrap(), b"save");
        let raw = temp.path().join("external.tar");
        let mut builder = tar::Builder::new(Vec::new());
        for name in ["first", "second"] {
            let mut header = tar::Header::new_gnu();
            header.set_size(4);
            header.set_mode(0o600);
            header.set_cksum();
            builder
                .append_data(&mut header, name, &b"data"[..])
                .unwrap();
        }
        fs::write(&raw, builder.into_inner().unwrap()).unwrap();
        let target = temp.path().join("out-tar");
        extract(&raw, &target, &Settings::default()).unwrap();
        assert_eq!(fs::read(target.join("first")).unwrap(), b"data");
        assert_eq!(fs::read(target.join("second")).unwrap(), b"data");
    }

    #[test]
    fn standalone_extract_rejects_invalid_archives_and_preserves_destinations() {
        let temp = TestDir::new("extract-safety");
        let archive = temp.path().join("input.tar.gz");
        fs::write(&archive, gzip_archive(&[("save", b"contents")])).unwrap();
        let existing = temp.path().join("existing");
        fs::create_dir(&existing).unwrap();
        fs::write(existing.join("keep"), b"keep").unwrap();
        assert!(extract(&archive, &existing, &Settings::default()).is_err());
        assert_eq!(fs::read(existing.join("keep")).unwrap(), b"keep");
        let target = temp.path().join("output");
        let dry = Settings {
            dry_run: true,
            ..Settings::default()
        };
        extract(&archive, &target, &dry).unwrap();
        assert!(!target.exists());
        let mut corrupt = fs::read(&archive).unwrap();
        let index = corrupt.len() - 8;
        corrupt[index] ^= 0xff;
        fs::write(&archive, corrupt).unwrap();
        assert!(extract(&archive, &target, &Settings::default()).is_err());
        assert!(!target.exists());
        fs::write(
            &archive,
            gzip_archive(&[("duplicate", b"a"), ("duplicate", b"b")]),
        )
        .unwrap();
        assert!(extract(&archive, &target, &Settings::default()).is_err());
        assert!(!target.exists());
        let zip = temp.path().join("unsafe.zip");
        fs::write(&zip, zip_archive(&[("../escape", b"bad")])).unwrap();
        assert!(extract(&zip, &target, &Settings::default()).is_err());
        assert!(!target.exists() && !temp.path().join("escape").exists());
    }

    #[test]
    fn standalone_extract_rejects_tar_hard_links() {
        let temp = TestDir::new("extract-hardlink");
        let archive = temp.path().join("input.tar");
        let target = temp.path().join("output");
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_mode(0o600);
        header.set_entry_type(tar::EntryType::Link);
        header.set_link_name("elsewhere").unwrap();
        header.set_cksum();
        builder
            .append_data(&mut header, "link", std::io::empty())
            .unwrap();
        fs::write(&archive, builder.into_inner().unwrap()).unwrap();
        assert!(extract(&archive, &target, &Settings::default()).is_err());
        assert!(!target.exists());
    }

    #[cfg(unix)]
    fn gzip_archive_with_symlink(path: &str, link_target: &str) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut archive = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_mode(0o777);
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_link_name(link_target).unwrap();
        header.set_cksum();
        archive.append_data(&mut header, path, io::empty()).unwrap();
        archive.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn legacy_manifest_defaults_to_the_tar_archive_format() {
        let manifest: DeploymentManifest = serde_json::from_str(
            r#"{
                "version": 1,
                "kind": "compress",
                "original_path": "/tmp/original",
                "backup_path": "/tmp/backup.tar.gz",
                "compression_method": "gzip",
                "ignore_rules": [],
                "partial_move": false,
                "created_at": 0
            }"#,
        )
        .unwrap();

        assert_eq!(manifest.archive_format, ArchiveFormat::Tar);
    }

    fn zip_archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let cursor = Cursor::new(Vec::new());
        let mut archive = zip::ZipWriter::new(cursor);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (path, data) in entries {
            archive.start_file(*path, options).unwrap();
            archive.write_all(data).unwrap();
        }
        archive.finish().unwrap().into_inner()
    }

    #[test]
    fn copied_backup_requires_explicit_authorization_for_recorded_destination() {
        let root = std::env::temp_dir().join(format!(
            "arkive-deploy-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let original = root.join("original.txt");
        let backup = root.join("backup.txt");
        fs::create_dir_all(&root).unwrap();
        fs::write(&original, "deploy me").unwrap();
        fs::copy(&original, &backup).unwrap();
        save_manifest(&original, &backup, BackupKind::Copy, None).unwrap();
        fs::remove_file(&original).unwrap();

        let denied = deploy(&backup, None, false, false, &Settings::default());
        assert!(denied.is_err());
        assert!(!original.exists());

        let explicit_target = root.join("explicit-target.txt");
        let explicitly_restored = deploy(
            &backup,
            Some(&explicit_target),
            false,
            false,
            &Settings::default(),
        )
        .unwrap();
        assert_eq!(explicitly_restored, explicit_target);
        assert_eq!(fs::read_to_string(&explicit_target).unwrap(), "deploy me");

        let restored = deploy(&backup, None, false, true, &Settings::default()).unwrap();

        assert_eq!(restored, original);
        assert_eq!(fs::read_to_string(&original).unwrap(), "deploy me");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn partial_move_cannot_merge_into_existing_destination_without_force() {
        let root = std::env::temp_dir().join(format!(
            "arkive-deploy-partial-move-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let target = root.join("target");
        let backup = root.join("backup");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&backup).unwrap();
        fs::write(target.join("replace.txt"), "original").unwrap();
        fs::write(backup.join("replace.txt"), "backup").unwrap();
        save_manifest_with_ignores(&target, &backup, BackupKind::Move, None, &[], true).unwrap();

        let denied = deploy(&backup, Some(&target), false, false, &Settings::default());

        assert!(denied.is_err());
        assert_eq!(
            fs::read_to_string(target.join("replace.txt")).unwrap(),
            "original"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn directory_backup_deploys_through_the_staged_no_clobber_path() {
        let temp = TestDir::new("deploy-directory");
        let original = temp.path().join("original");
        let backup = temp.path().join("backup");
        let target = temp.path().join("target");
        fs::create_dir_all(backup.join("nested")).unwrap();
        fs::write(backup.join("save.dat"), b"save").unwrap();
        fs::write(backup.join("nested/settings.dat"), b"settings").unwrap();
        save_manifest(&original, &backup, BackupKind::Copy, None).unwrap();

        deploy(&backup, Some(&target), false, false, &Settings::default()).unwrap();

        assert_eq!(fs::read(target.join("save.dat")).unwrap(), b"save");
        assert_eq!(
            fs::read(target.join("nested/settings.dat")).unwrap(),
            b"settings"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_destination_requires_force() {
        let root = std::env::temp_dir().join(format!(
            "arkive-deploy-dangling-link-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let backup = root.join("backup.txt");
        let target = root.join("target.txt");
        let external_target = root.join("external.txt");
        fs::create_dir_all(&root).unwrap();
        fs::write(&backup, "backup").unwrap();
        symlink(&external_target, &target).unwrap();
        save_manifest(&target, &backup, BackupKind::Copy, None).unwrap();

        let denied = deploy(&backup, None, false, true, &Settings::default());

        assert!(denied.is_err());
        assert!(!external_target.exists());
        assert!(
            fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn late_file_destination_is_not_overwritten_without_force() {
        let temp = TestDir::new("deploy-late-file");
        let staged = temp.path().join("staged.txt");
        let target = temp.path().join("target.txt");
        fs::write(&staged, b"deployment").unwrap();
        fs::write(&target, b"late writer").unwrap();

        // Model a destination created after `deploy` made its initial check.
        assert!(publish_new(&staged, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"late writer");
        assert_eq!(fs::read(&staged).unwrap(), b"deployment");
    }

    #[test]
    fn late_directory_destination_is_not_overwritten_without_force() {
        let temp = TestDir::new("deploy-late-directory");
        let staged = temp.path().join("staged");
        let target = temp.path().join("target");
        fs::create_dir(&staged).unwrap();
        fs::write(staged.join("replacement.txt"), b"deployment").unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep.txt"), b"late writer").unwrap();

        // This is the directory equivalent of a late destination collision.
        assert!(publish_new(&staged, &target).is_err());
        assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"late writer");
        assert_eq!(
            fs::read(staged.join("replacement.txt")).unwrap(),
            b"deployment"
        );
    }

    #[test]
    fn forced_publish_replaces_only_after_staging_is_complete() {
        let temp = TestDir::new("deploy-force-replace");
        let staged = temp.path().join("staged");
        let target = temp.path().join("target");
        fs::create_dir(&staged).unwrap();
        fs::write(staged.join("replacement.txt"), b"deployment").unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep.txt"), b"previous deployment").unwrap();

        publish_staged(&staged, &target, true).unwrap();
        assert!(!staged.exists());
        assert_eq!(
            fs::read(target.join("replacement.txt")).unwrap(),
            b"deployment"
        );
        assert!(!target.join("keep.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn forced_tar_deploy_rejects_symlink_root_without_replacing_target() {
        let temp = TestDir::new("deploy-tar-symlink-root");
        let backup = temp.path().join("backup.tar.gz");
        let target = temp.path().join("target");
        let outside = temp.path().join("outside");
        fs::write(
            &backup,
            gzip_archive_with_symlink("root", outside.to_str().unwrap()),
        )
        .unwrap();
        fs::write(&target, b"previous deployment").unwrap();
        save_manifest(
            &target,
            &backup,
            BackupKind::Compress,
            Some(CompressionMethod::Gzip),
        )
        .unwrap();

        assert!(deploy(&backup, Some(&target), true, false, &Settings::default()).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"previous deployment");

        fs::remove_file(&target).unwrap();
        assert!(deploy(&backup, Some(&target), true, false, &Settings::default()).is_err());
        assert!(!target.exists());
    }

    #[cfg(unix)]
    #[test]
    fn forced_tar_deploy_rejects_nested_symlink_without_replacing_target() {
        let temp = TestDir::new("deploy-tar-symlink-nested");
        let backup = temp.path().join("backup.tar.gz");
        let target = temp.path().join("target");
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut archive = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(4);
        header.set_mode(0o600);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        archive
            .append_data(&mut header, "root/save", Cursor::new(b"save"))
            .unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_mode(0o777);
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_link_name("../../outside").unwrap();
        header.set_cksum();
        archive
            .append_data(&mut header, "root/link", io::empty())
            .unwrap();
        fs::write(&backup, archive.into_inner().unwrap().finish().unwrap()).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep"), b"previous deployment").unwrap();
        save_manifest(
            &target,
            &backup,
            BackupKind::Compress,
            Some(CompressionMethod::Gzip),
        )
        .unwrap();

        assert!(deploy(&backup, Some(&target), true, false, &Settings::default()).is_err());
        assert_eq!(
            fs::read(target.join("keep")).unwrap(),
            b"previous deployment"
        );
    }

    #[test]
    fn forced_tar_deploy_replaces_target_with_regular_file() {
        let temp = TestDir::new("deploy-tar-force-regular");
        let backup = temp.path().join("backup.tar.gz");
        let target = temp.path().join("target");
        fs::write(&backup, gzip_archive(&[("root", b"replacement")])).unwrap();
        fs::write(&target, b"previous deployment").unwrap();
        save_manifest(
            &target,
            &backup,
            BackupKind::Compress,
            Some(CompressionMethod::Gzip),
        )
        .unwrap();

        deploy(&backup, Some(&target), true, false, &Settings::default()).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"replacement");
    }

    #[cfg(unix)]
    #[test]
    fn forced_tar_deploy_accepts_arkive_backup_with_source_symlink() {
        let temp = TestDir::new("deploy-tar-source-symlink");
        let source = temp.path().join("source");
        let backup = temp.path().join("backup.tar.gz");
        let target = temp.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("save"), b"save data").unwrap();
        symlink(source.join("save"), source.join("link")).unwrap();
        FileManager::new(&source, &backup, &Settings::default())
            .compress_path(CompressionMethod::Gzip, false)
            .unwrap();
        fs::create_dir(&target).unwrap();
        save_manifest(
            &target,
            &backup,
            BackupKind::Compress,
            Some(CompressionMethod::Gzip),
        )
        .unwrap();

        deploy(&backup, Some(&target), true, false, &Settings::default()).unwrap();
        assert_eq!(fs::read(target.join("link")).unwrap(), b"save data");
        assert!(fs::symlink_metadata(target.join("link")).unwrap().is_file());
    }

    #[test]
    fn archive_extraction_stops_at_the_entry_limit() {
        let temp = TestDir::new("deploy-archive-entry-limit");
        let bytes = gzip_archive(&[("first", b"one"), ("second", b"two")]);
        let limits = ArchiveLimits {
            entries: 1,
            file_bytes: 10,
            total_bytes: 10,
            path_bytes: 64,
            path_depth: 4,
        };

        assert!(
            extract_archive_limited(GzDecoder::new(Cursor::new(bytes)), temp.path(), limits)
                .is_err()
        );
        assert_eq!(fs::read(temp.path().join("first")).unwrap(), b"one");
        assert!(!temp.path().join("second").exists());
    }

    #[test]
    fn archive_extraction_rejects_expanded_byte_budget_before_writing_entry() {
        let temp = TestDir::new("deploy-archive-byte-limit");
        let bytes = gzip_archive(&[("first", b"four"), ("second", b"four")]);
        let limits = ArchiveLimits {
            entries: 3,
            file_bytes: 4,
            total_bytes: 6,
            path_bytes: 64,
            path_depth: 4,
        };

        assert!(
            extract_archive_limited(GzDecoder::new(Cursor::new(bytes)), temp.path(), limits)
                .is_err()
        );
        assert_eq!(fs::read(temp.path().join("first")).unwrap(), b"four");
        assert!(!temp.path().join("second").exists());
    }

    #[test]
    fn standalone_extraction_counts_sparse_holes_against_file_limits() {
        let temp = TestDir::new("extract-sparse");
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::GNUSparse);
        header.set_size(3);
        header.set_mode(0o600);
        let gnu = header.as_gnu_mut().unwrap();
        gnu.set_real_size(515);
        gnu.sparse[0].set_offset(512);
        gnu.sparse[0].set_length(3);
        builder
            .append_data(&mut header, "sparse", &b"end"[..])
            .unwrap();
        let bytes = builder.into_inner().unwrap();
        let path = temp.path().join("sparse");
        let limits = ArchiveLimits {
            file_bytes: 514,
            ..super::ARCHIVE_LIMITS
        };
        let error =
            super::extract_tar_with_policy(&bytes[..], temp.path(), limits, true).unwrap_err();
        assert!(error.to_string().contains("per-file limit"), "{error}");
        assert!(!path.exists());
        super::extract_tar_with_policy(&bytes[..], temp.path(), super::ARCHIVE_LIMITS, true)
            .unwrap();
        assert_eq!(fs::read(path).unwrap(), [&[0u8; 512][..], b"end"].concat());
    }

    #[test]
    fn archive_extraction_rejects_oversized_file_before_writing() {
        let temp = TestDir::new("deploy-archive-file-limit");
        let bytes = gzip_archive(&[("oversized", b"five!")]);
        let limits = ArchiveLimits {
            entries: 1,
            file_bytes: 4,
            total_bytes: 10,
            path_bytes: 64,
            path_depth: 4,
        };

        assert!(
            extract_archive_limited(GzDecoder::new(Cursor::new(bytes)), temp.path(), limits)
                .is_err()
        );
        assert!(!temp.path().join("oversized").exists());
    }

    #[test]
    fn archive_extraction_rejects_excessive_path_depth_before_writing() {
        let temp = TestDir::new("deploy-archive-depth-limit");
        let bytes = gzip_archive(&[("one/two/three", b"data")]);
        let limits = ArchiveLimits {
            entries: 1,
            file_bytes: 10,
            total_bytes: 10,
            path_bytes: 64,
            path_depth: 2,
        };

        assert!(
            extract_archive_limited(GzDecoder::new(Cursor::new(bytes)), temp.path(), limits)
                .is_err()
        );
        assert!(!temp.path().join("one").exists());
    }

    #[test]
    fn compressed_deploy_uses_the_bounded_extractor() {
        let temp = TestDir::new("deploy-archive");
        let original = temp.path().join("original.dat");
        let backup = temp.path().join("backup.tar.gz");
        let target = temp.path().join("target.dat");
        fs::write(&backup, gzip_archive(&[("save.dat", b"save")])).unwrap();
        save_manifest(
            &original,
            &backup,
            BackupKind::Compress,
            Some(crate::file_module::compress::CompressionMethod::Gzip),
        )
        .unwrap();

        deploy(&backup, Some(&target), false, false, &Settings::default()).unwrap();
        assert_eq!(fs::read(target).unwrap(), b"save");
    }

    #[test]
    fn lz4_backup_deploys_through_the_bounded_extractor() {
        let temp = TestDir::new("deploy-lz4-archive");
        let original = temp.path().join("original.dat");
        let backup = temp.path().join("backup.tar.lz4");
        let target = temp.path().join("target.dat");
        fs::write(&original, b"save quickly").unwrap();

        FileManager::new(&original, &backup, &Settings::default())
            .compress_path(CompressionMethod::Lz4, false)
            .unwrap();
        save_manifest(
            &original,
            &backup,
            BackupKind::Compress,
            Some(CompressionMethod::Lz4),
        )
        .unwrap();

        deploy(&backup, Some(&target), false, false, &Settings::default()).unwrap();
        assert_eq!(fs::read(target).unwrap(), b"save quickly");
    }

    #[test]
    fn xz_backup_deploys_through_the_bounded_extractor() {
        let temp = TestDir::new("deploy-xz-archive");
        let original = temp.path().join("original.dat");
        let backup = temp.path().join("backup.tar.xz");
        let target = temp.path().join("target.dat");
        fs::write(&original, b"save compactly").unwrap();

        FileManager::new(&original, &backup, &Settings::default())
            .compress_path(CompressionMethod::Xz, false)
            .unwrap();
        save_manifest(
            &original,
            &backup,
            BackupKind::Compress,
            Some(CompressionMethod::Xz),
        )
        .unwrap();

        deploy(&backup, Some(&target), false, false, &Settings::default()).unwrap();
        assert_eq!(fs::read(target).unwrap(), b"save compactly");
    }

    #[test]
    fn bzip2_backup_deploys_through_the_bounded_extractor() {
        let temp = TestDir::new("deploy-bzip2-archive");
        let original = temp.path().join("original.dat");
        let backup = temp.path().join("backup.tar.bz2");
        let target = temp.path().join("target.dat");
        fs::write(&original, b"save portably").unwrap();

        FileManager::new(&original, &backup, &Settings::default())
            .compress_path(CompressionMethod::Bzip2, false)
            .unwrap();
        save_manifest(
            &original,
            &backup,
            BackupKind::Compress,
            Some(CompressionMethod::Bzip2),
        )
        .unwrap();

        deploy(&backup, Some(&target), false, false, &Settings::default()).unwrap();
        assert_eq!(fs::read(target).unwrap(), b"save portably");
    }

    #[test]
    fn zip_backup_deploys_through_the_bounded_extractor() {
        let temp = TestDir::new("deploy-zip-archive");
        let original = temp.path().join("original.dat");
        let backup = temp.path().join("backup.zip");
        let target = temp.path().join("target.dat");
        fs::write(&original, b"save portably everywhere").unwrap();

        FileManager::new(&original, &backup, &Settings::default())
            .compress_zip_path(false)
            .unwrap();
        save_compressed_manifest_with_ignores(&original, &backup, None, ArchiveFormat::Zip, &[])
            .unwrap();

        deploy(&backup, Some(&target), false, false, &Settings::default()).unwrap();
        assert_eq!(fs::read(target).unwrap(), b"save portably everywhere");
    }

    #[test]
    fn zip_deployment_rejects_unsafe_entry_paths() {
        let temp = TestDir::new("deploy-zip-unsafe-path");
        let original = temp.path().join("original.dat");
        let backup = temp.path().join("backup.zip");
        let target = temp.path().join("target.dat");
        fs::write(&backup, zip_archive(&[("../escaped.dat", b"not allowed")])).unwrap();
        save_compressed_manifest_with_ignores(&original, &backup, None, ArchiveFormat::Zip, &[])
            .unwrap();

        assert!(deploy(&backup, Some(&target), false, false, &Settings::default()).is_err());
        assert!(!target.exists());
        assert!(!temp.path().join("escaped.dat").exists());
    }
}
