//! Read, validate, and publish shared profile files in the vault.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use super::{FORMAT, MAX_PROFILE_BYTES, Profile, VERSION, profile_name};
use crate::error::AppError;
use crate::vault::{CONTROL, exists, invalid, io_at, require_directory, with_scratch, write_new};

pub(super) fn profile_path(root: &Path, name: &str) -> Result<PathBuf, AppError> {
    profile_name(name)?;
    Ok(root
        .join(CONTROL)
        .join("profiles")
        .join(format!("{name}.json")))
}

fn validate_profile(profile: &Profile, name: &str) -> Result<(), AppError> {
    if profile.format != FORMAT || profile.version != VERSION {
        return Err(invalid("Unsupported profile format/version"));
    }
    profile_name(name)?;
    if profile.name != name {
        return Err(invalid(format!(
            "Profile name does not match its file: {name:?}"
        )));
    }
    if !profile.source.is_absolute() {
        return Err(invalid(format!(
            "Profile source must be an absolute path: {:?}",
            profile.source
        )));
    }
    Ok(())
}

pub(super) fn load(root: &Path, name: &str) -> Result<Profile, AppError> {
    let path = profile_path(root, name)?;
    let metadata = io_at(fs::symlink_metadata(&path), "inspect profile", &path)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(invalid(format!("Profile must be a regular file: {path:?}")));
    }
    let mut bytes = Vec::new();
    io_at(
        File::open(&path)?
            .take(MAX_PROFILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes),
        "read profile",
        &path,
    )?;
    if bytes.len() > MAX_PROFILE_BYTES {
        return Err(invalid(format!(
            "Profile exceeds {MAX_PROFILE_BYTES} bytes"
        )));
    }
    let profile: Profile = serde_json::from_slice(&bytes)
        .map_err(|error| invalid(format!("Invalid profile {name:?}: {error}")))?;
    validate_profile(&profile, name)?;
    Ok(profile)
}

pub(super) fn all(root: &Path) -> Result<Vec<Profile>, AppError> {
    let directory = root.join(CONTROL).join("profiles");
    require_directory(&directory)?;
    let mut result = Vec::new();
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let file_name = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid("Profile file names must be UTF-8"))?;
        let name = file_name.strip_suffix(".json").ok_or_else(|| {
            invalid(format!(
                "Unexpected entry in profiles directory: {file_name:?}"
            ))
        })?;
        result.push(load(root, name)?);
    }
    result.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(result)
}

pub(super) fn publish(
    root: &Path,
    name: &str,
    destination: &Path,
    bytes: &[u8],
) -> Result<(), AppError> {
    with_scratch(root, |scratch| {
        let staged = scratch.join("profile.json");
        write_new(&staged, bytes)?;
        if exists(destination)? {
            return Err(invalid(format!(
                "Profile appeared during creation: {name:?}"
            )));
        }
        io_at(
            fs::rename(&staged, destination),
            "publish profile",
            destination,
        )?;
        load(root, name)?;
        Ok(())
    })
}
