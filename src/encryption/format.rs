//! Arkive v1. Every record authenticates the entire header as associated data.
use crate::error::AppError;
use aead_stream::{DecryptorBE32, EncryptorBE32, aead::Payload};
use chacha20poly1305::XChaCha20Poly1305;
use std::io::{Read, Write};
use zeroize::Zeroizing;

const MAGIC: &[u8; 8] = b"ARKENC\0\x01";
pub(super) const CHUNK: usize = 256 * 1024;
const TAG: usize = 16;

// 8 bytes of magic/version, 16 salt bytes and 19 STREAM nonce bytes.
pub(super) struct Header([u8; 43]);

impl Header {
    pub(super) fn generate() -> Result<Self, AppError> {
        let mut bytes = [0; 43];
        bytes[..8].copy_from_slice(MAGIC);
        getrandom::fill(&mut bytes[8..]).map_err(std::io::Error::other)?;
        Ok(Self(bytes))
    }

    pub(super) fn read(mut input: impl Read) -> Result<Self, AppError> {
        let mut bytes = [0; 43];
        input.read_exact(&mut bytes[..8])?;
        if &bytes[..8] == b"age-encr" {
            return Err(AppError::InvalidInput(
                "This looks like an age file. Decrypt it with an age-compatible tool.".into(),
            ));
        }
        if &bytes[..8] != MAGIC {
            return Err(AppError::InvalidInput(
                "Unknown Arkive encryption format or version".into(),
            ));
        }
        input.read_exact(&mut bytes[8..])?;
        Ok(Self(bytes))
    }

    pub(super) fn salt(&self) -> &[u8; 16] {
        self.0[8..24].try_into().unwrap()
    }

    fn nonce(&self) -> &[u8; 19] {
        self.0[24..].try_into().unwrap()
    }

    fn payload<'a>(&'a self, msg: &'a [u8]) -> Payload<'a, 'a> {
        Payload { msg, aad: &self.0 }
    }

    pub(super) fn encrypt(
        &self,
        mut input: impl Read,
        mut out: impl Write,
        key: &[u8; 32],
    ) -> Result<(), AppError> {
        let mut stream = EncryptorBE32::<XChaCha20Poly1305>::new(key.into(), self.nonce().into());
        out.write_all(&self.0)?;
        let mut buf = Zeroizing::new(vec![0; CHUNK]);
        let failure = |_| AppError::InvalidInput("Could not encrypt stream".into());
        loop {
            let n = fill(&mut input, &mut buf)?;
            // Always terminate with a short authenticated record, even for exact multiples.
            if n < CHUNK {
                out.write_all(
                    &stream
                        .encrypt_last(self.payload(&buf[..n]))
                        .map_err(failure)?,
                )?;
                return Ok(());
            }
            out.write_all(&stream.encrypt_next(self.payload(&buf)).map_err(failure)?)?;
        }
    }

    pub(super) fn decrypt(
        &self,
        mut input: impl Read,
        mut out: impl Write,
        key: &[u8; 32],
    ) -> Result<(), AppError> {
        let mut stream = DecryptorBE32::<XChaCha20Poly1305>::new(key.into(), self.nonce().into());
        let mut buf = vec![0; CHUNK + TAG];
        let failure =
            |_| AppError::InvalidInput("Incorrect password or damaged encrypted file".into());
        loop {
            let n = fill(&mut input, &mut buf)?;
            if n < buf.len() {
                let last = stream
                    .decrypt_last(self.payload(&buf[..n]))
                    .map_err(failure)?;
                out.write_all(&Zeroizing::new(last))?;
                return Ok(());
            }
            let block = stream.decrypt_next(self.payload(&buf)).map_err(failure)?;
            out.write_all(&Zeroizing::new(block))?;
        }
    }
}

// A short read does not imply EOF. Only the terminal record may be short.
fn fill(input: &mut impl Read, mut buf: &mut [u8]) -> std::io::Result<usize> {
    let size = buf.len();
    while !buf.is_empty() {
        match input.read(buf) {
            Ok(0) => break,
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(size - buf.len())
}
