use crate::error::AppError;
use argon2::{Algorithm, Argon2, Params, Version};
use zeroize::Zeroizing;

pub(super) fn password(confirm: bool) -> Result<Zeroizing<String>, AppError> {
    let password = Zeroizing::new(rpassword::prompt_password("Password: ")?);
    if password.is_empty() {
        return Err(AppError::InvalidInput("Password cannot be empty".into()));
    }
    if confirm {
        let repeated = Zeroizing::new(rpassword::prompt_password("Confirm password: ")?);
        if password != repeated {
            return Err(AppError::InvalidInput("Passwords do not match".into()));
        }
    }
    Ok(password)
}

/// Version 1 uses the RFC 9106 second recommended Argon2id profile.
/// Never accept a memory or CPU cost supplied by an input file.
pub(super) fn derive_v1(password: &[u8], salt: &[u8; 16]) -> Result<Zeroizing<[u8; 32]>, AppError> {
    let mut key = Zeroizing::new([0; 32]);
    let params = Params::new(65536, 3, 4, Some(32))
        .map_err(|err| AppError::InvalidInput(err.to_string()))?;
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password, salt, key.as_mut())
        .map_err(|err| AppError::InvalidInput(err.to_string()))?;
    Ok(key)
}
