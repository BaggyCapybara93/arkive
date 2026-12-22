use std::fs;
use std::path::Path;

use chrono::Utc;

use super::storage::{all, load, profile_path, publish};
use super::{FORMAT, Profile, VERSION, bindings, source_path};
use crate::error::AppError;
use crate::vault::{VaultLock, combine, ensure_unlocked, exists, invalid, io_at, root, validate};

pub fn add(path: &Path, name: &str, source: &Path, dry_run: bool) -> Result<(), AppError> {
    let root = root(path)?;
    if !validate(&root)? {
        return Err(invalid(format!(
            "No vault at {root:?}; run vault init first"
        )));
    }
    let destination = profile_path(&root, name)?;
    let source = source_path(&root, source)?;
    if dry_run {
        ensure_unlocked(&root)?;
        if exists(&destination)? {
            let existing = load(&root, name)?;
            if existing.source != source || bindings::has_binding(&root, name)? {
                return Err(invalid(format!("Profile already exists: {name:?}")));
            }
            println!("[DRY-RUN] Would approve profile {name:?} for {source:?} on this host");
            return Ok(());
        }
        println!("[DRY-RUN] Would add profile {name:?} for {source:?}; no profile written");
        return Ok(());
    }

    let lock = VaultLock::acquire(&root)?;
    let result = (|| {
        validate(&root)?;
        if exists(&destination)? {
            let existing = load(&root, name)?;
            if existing.source != source || bindings::has_binding(&root, name)? {
                return Err(invalid(format!("Profile already exists: {name:?}")));
            }
            bindings::bind(&root, name, &source, false)?;
            return Ok(());
        }
        let profile = Profile {
            format: FORMAT.into(),
            version: VERSION,
            name: name.into(),
            source: source.clone(),
            created_at: Utc::now(),
        };
        let bytes = serde_json::to_vec_pretty(&profile)
            .map_err(|error| invalid(format!("Could not encode profile: {error}")))?;
        bindings::bind(&root, name, &source, true)?;
        publish(&root, name, &destination, &bytes)
    })();
    combine(result, lock.release())?;
    println!("Profile {name:?} added");
    Ok(())
}

pub fn list(path: &Path, json: bool) -> Result<(), AppError> {
    let root = root(path)?;
    if !validate(&root)? {
        return Err(invalid(format!(
            "No vault at {root:?}; run vault init first"
        )));
    }
    let profiles = all(&root)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&profiles).map_err(|error| invalid(error.to_string()))?
        );
    } else if profiles.is_empty() {
        println!("No profiles in {root:?}");
    } else {
        for profile in profiles {
            println!("{}  source={:?}", profile.name, profile.source);
        }
    }
    Ok(())
}

pub fn remove(path: &Path, name: &str, dry_run: bool) -> Result<(), AppError> {
    let root = root(path)?;
    let profile = load(&root, name)?;
    let destination = profile_path(&root, name)?;
    if dry_run {
        ensure_unlocked(&root)?;
        println!(
            "[DRY-RUN] Would remove profile {:?}; snapshots and save data would be preserved",
            profile.name
        );
        return Ok(());
    }
    let lock = VaultLock::acquire(&root)?;
    let result = (|| {
        validate(&root)?;
        load(&root, name)?;
        bindings::remove(&root, name)?;
        io_at(
            fs::remove_file(&destination),
            "remove profile",
            &destination,
        )
    })();
    combine(result, lock.release())?;
    println!("Profile {name:?} removed; snapshots and save data were preserved");
    Ok(())
}
