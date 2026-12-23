use super::*;
use crate::test::TestDir;
use std::fs;
use std::io::Write;

fn encode(data: &[u8]) -> Vec<u8> {
    let header = Header::generate().unwrap();
    let mut encrypted = Vec::new();
    header.encrypt(data, &mut encrypted, &[42; 32]).unwrap();
    encrypted
}

fn decode(mut data: &[u8], out: impl Write) -> Result<(), AppError> {
    Header::read(&mut data)?.decrypt(data, out, &[42; 32])
}

#[test]
fn v1_record_matches_libsodium_fixture() {
    // Generated using libsodium XChaCha20-Poly1305-IETF with counter 0 and final flag 1.
    let mut fixture = b"ARKENC\0\x01".to_vec();
    fixture.extend(0..35);
    fixture.extend([
        188, 134, 146, 67, 251, 206, 118, 208, 27, 72, 38, 245, 234, 15, 12, 204, 153, 222, 180,
        108, 232, 240,
    ]);
    let mut output = Vec::new();
    decode(&fixture, &mut output).unwrap();
    assert_eq!(output, b"arkive");
}

#[test]
fn stream_boundaries_and_randomized_headers() {
    for size in [
        0,
        1,
        format::CHUNK - 1,
        format::CHUNK,
        format::CHUNK + 1,
        2 * format::CHUNK,
    ] {
        let plaintext = vec![5; size];
        let encrypted = encode(&plaintext);
        let mut restored = Vec::new();
        decode(&encrypted, &mut restored).unwrap();
        assert_eq!(restored, plaintext);
    }
    assert_ne!(encode(b"data"), encode(b"data"));
}

#[test]
fn invalid_records_never_publish_partial_plaintext() {
    let temp = TestDir::new("encryption-invalid");
    let dest = temp.path().join("restored");
    let encrypted = encode(&vec![5; format::CHUNK * 2]);
    let reject = |invalid: &[u8]| {
        assert!(files::publish(&dest, |file| decode(invalid, file)).is_err());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    };
    for index in [0, 7, 8, 24, 43, encrypted.len() - 1] {
        let mut altered = encrypted.clone();
        altered[index] ^= 1;
        reject(&altered);
    }
    reject(&encrypted[..encrypted.len() - 16]);
    reject(&encrypted[..encrypted.len() - 1]);
    let mut extra = encrypted.clone();
    extra.push(0);
    reject(&extra);
    let mut reordered = encrypted;
    reordered[43..].rotate_left(format::CHUNK + 16);
    reject(&reordered);
}

#[test]
fn wrong_password_fails_and_correct_password_restores() {
    let header = Header::generate().unwrap();
    let key = keys::derive_v1(b"example", header.salt()).unwrap();
    let mut encrypted = Vec::new();
    header
        .encrypt(&b"example file"[..], &mut encrypted, &key)
        .unwrap();
    let mut input = encrypted.as_slice();
    let parsed = Header::read(&mut input).unwrap();
    let wrong = keys::derive_v1(b"incorrect", parsed.salt()).unwrap();
    let mut output = Vec::new();
    assert!(parsed.decrypt(input, &mut output, &wrong).is_err());
    assert!(output.is_empty());
    parsed.decrypt(input, &mut output, &key).unwrap();
    assert_eq!(output, b"example file");
}

#[test]
fn decryption_preview_checks_format_without_writing() {
    let temp = TestDir::new("encryption-preview");
    let input = temp.path().join("input");
    let output = temp.path().join("out");
    fs::write(&input, encode(b"example")).unwrap();
    decrypt(&input, &output, true).unwrap();
    fs::write(&input, b"age-encryption.org/v1\n").unwrap();
    assert!(
        decrypt(&input, &output, true)
            .unwrap_err()
            .to_string()
            .contains("age-compatible")
    );
    assert!(!output.exists());
}

#[test]
fn dry_runs_and_rejections_do_not_prompt_or_overwrite() {
    let temp = TestDir::new("encryption-validation");
    let input = temp.path().join("input");
    let output = temp.path().join("output");
    fs::write(&input, b"original").unwrap();
    encrypt(&input, &output, true).unwrap();
    assert!(encrypt(&input, &input, false).is_err());
    assert!(encrypt(temp.path(), &output, false).is_err());
    assert!(encrypt(&input, &temp.path().join("test.age"), false).is_err());
    assert!(decrypt(&input, &output, false).is_err());
    assert!(!output.exists());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&input, &output).unwrap();
        assert!(encrypt(&output, &temp.path().join("other"), false).is_err());
        assert!(encrypt(&input, &output, false).is_err());
    }
    assert_eq!(fs::read(input).unwrap(), b"original");
}

#[test]
fn late_destination_collision_preserves_competing_file() {
    let temp = TestDir::new("encryption-collision");
    let dest = temp.path().join("dest");
    assert!(
        files::publish(&dest, |file| {
            file.write_all(b"partial")?;
            fs::write(&dest, b"other")?;
            Ok(())
        })
        .is_err()
    );
    assert_eq!(fs::read(dest).unwrap(), b"other");
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
}
