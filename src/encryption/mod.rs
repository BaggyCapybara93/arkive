//! Standalone password encryption. Keep credentials, wire format and file publication separate.
mod files;
mod format;
mod keys;
#[cfg(test)]
mod tests;

use crate::error::AppError;
use format::Header;
use std::path::Path;

pub fn encrypt(src: &Path, dest: &Path, dry_run: bool) -> Result<(), AppError> {
    let input = files::open(src)?;
    files::parent(dest)?;
    if dest
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("age"))
    {
        return Err(AppError::InvalidInput(
            "Use .arkenc for Arkive encryption. The .age extension belongs to a different format."
                .into(),
        ));
    }
    if dry_run {
        println!("[DRY-RUN] Would encrypt {src:?} to {dest:?}");
        return Ok(());
    }
    let header = Header::generate()?;
    let key = keys::derive_v1(keys::password(true)?.as_bytes(), header.salt())?;
    files::publish(dest, |out| header.encrypt(input, out, &key))
}

pub fn decrypt(src: &Path, dest: &Path, dry_run: bool) -> Result<(), AppError> {
    let mut input = files::open(src)?;
    files::parent(dest)?;
    let header = Header::read(&mut input)?;
    if dry_run {
        println!("[DRY-RUN] Would decrypt {src:?} to {dest:?} (contents unverified)");
        return Ok(());
    }
    let key = keys::derive_v1(keys::password(false)?.as_bytes(), header.salt())?;
    files::publish(dest, |out| header.decrypt(input, out, &key))
}
