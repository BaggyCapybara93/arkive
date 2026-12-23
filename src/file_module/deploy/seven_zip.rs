use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use sevenz_rust2::{ArchiveEntry, ArchiveReader, Password};

use super::{ArchiveLimits, FileManagerError, validate_archive_path};
use FileManagerError::InvalidInput;

const MEMORY_LIMIT_KIB: usize = 256 * 1024;

fn entry_path(entry: &ArchiveEntry) -> PathBuf {
    // Windows tools may store backslashes. Validate and write the same normalized path.
    PathBuf::from(entry.name().replace('\\', "/"))
}

fn validate_entry(
    entry: &ArchiveEntry,
    path: &Path,
    limits: ArchiveLimits,
) -> Result<(), FileManagerError> {
    validate_archive_path(path, limits)?;
    if entry.name().contains([':', '\0']) || path == Path::new(".") {
        return Err(InvalidInput(format!("Unsafe 7z entry path: {path:?}")));
    }
    // 7z stores Windows reparse points in the low bits and POSIX modes in the high bits.
    let attrs = entry.windows_attributes();
    let kind = (attrs >> 16) & 0o170000;
    let expected = if entry.is_directory() {
        0o040000
    } else {
        0o100000
    };
    if entry.is_anti_item()
        || attrs & 0x400 != 0
        || (kind != 0 && kind != expected)
        || (entry.is_directory() && (entry.has_stream() || entry.size() != 0))
    {
        return Err(InvalidInput(format!(
            "Unsupported 7z entry type at {path:?}"
        )));
    }
    if entry.size() > limits.file_bytes {
        return Err(InvalidInput(format!(
            "7z entry exceeds the per-file limit: {path:?}"
        )));
    }
    Ok(())
}

pub(super) fn extract(
    file: File,
    staging: &Path,
    limits: ArchiveLimits,
) -> Result<(), FileManagerError> {
    let mut reader =
        ArchiveReader::new_with_memory_limit(file, Password::empty(), MEMORY_LIMIT_KIB)?;
    let archive = reader.archive();
    if archive.files.len() as u64 > limits.entries {
        return Err(InvalidInput(
            "7z entry count exceeds the archive limit".into(),
        ));
    }
    let mut paths = HashSet::new();
    let mut remaining = limits.total_bytes;
    for (index, entry) in archive.files.iter().enumerate() {
        if archive.is_file_encrypted(index) {
            return Err(InvalidInput(
                "Encrypted 7z entries are not supported".into(),
            ));
        }
        let path = entry_path(entry);
        validate_entry(entry, &path, limits)?;
        if !paths.insert(path.clone()) {
            return Err(InvalidInput(format!("Duplicate 7z entry: {path:?}")));
        }
        remaining = remaining
            .checked_sub(entry.size())
            .ok_or_else(|| InvalidInput("7z archive exceeds the expanded-size limit".into()))?;
    }

    // Read each solid block once, including its checksum, before publishing any files.
    reader.for_each_entries(|entry, input| {
        let path = entry_path(entry);
        if !paths.remove(&path) {
            return Err(sevenz_rust2::Error::Other("Unexpected 7z entry".into()));
        }
        let output = staging.join(path);
        if entry.is_directory() {
            fs::create_dir_all(output)?;
        } else {
            if let Some(parent) = output.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut file = File::create_new(output)?;
            let copied = io::copy(&mut input.take(entry.size() + 1), &mut file)?;
            if copied != entry.size() {
                return Err(sevenz_rust2::Error::Other("7z entry size mismatch".into()));
            }
        }
        Ok(true)
    })?;
    if !paths.is_empty() {
        return Err(InvalidInput("7z archive has missing entries".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_module::{FileManager, compress::ArchiveFormat, deploy};
    use crate::settings::Settings;
    use crate::test::TestDir;
    use sevenz_rust2::ArchiveWriter;

    #[test]
    fn seven_zip_solid_round_trip_and_deploy() {
        let temp = TestDir::new("7z-roundtrip");
        let source = temp.path().join("saves");
        fs::create_dir_all(source.join("nested/empty")).unwrap();
        fs::write(source.join("empty.dat"), []).unwrap();
        for i in 0..18 {
            fs::write(source.join(format!("nested/slot-{i}")), [i; 512]).unwrap();
        }
        let backup = temp.path().join("backup.7z");
        let settings = Settings::default();
        let format = "7z".parse::<ArchiveFormat>().unwrap();
        FileManager::new(&source, &backup, &settings)
            .compress_container_filtered(format, false, None, None)
            .unwrap();
        let archive = sevenz_rust2::Archive::open(&backup).unwrap();
        assert!(archive.is_solid);
        assert!(
            archive
                .files
                .iter()
                .filter(|e| e.is_directory())
                .all(|e| e.windows_attributes() & 0x10 != 0)
        );
        let target = temp.path().join("out");
        deploy::extract(&backup, &target, &settings).unwrap();
        assert!(deploy::extract(&backup, &target, &settings).is_err());
        deploy::save_compressed_manifest_with_ignores(&source, &backup, None, format, &[]).unwrap();
        let restored = temp.path().join("restored");
        deploy::deploy(&backup, Some(&restored), false, false, &settings).unwrap();
        for root in [target.join("saves"), restored] {
            assert!(root.join("nested/empty").is_dir());
            assert_eq!(fs::read(root.join("empty.dat")).unwrap(), b"");
            for i in 0..18 {
                assert_eq!(
                    fs::read(root.join(format!("nested/slot-{i}"))).unwrap(),
                    [i; 512]
                );
            }
        }
    }

    #[test]
    fn seven_zip_rejects_invalid_entries_and_preserves_existing_files() {
        let temp = TestDir::new("7z-invalid");
        let backup = temp.path().join("invalid.7z");
        let output = temp.path().join("out");
        for name in [
            "../outside",
            r"..\outside",
            "C:/outside",
            "/outside",
            "duplicate",
        ] {
            let mut writer = ArchiveWriter::create(&backup).unwrap();
            for path in ["duplicate", name] {
                writer
                    .push_archive_entry::<File>(ArchiveEntry::new_file(path), None)
                    .unwrap();
            }
            writer.finish().unwrap();
            assert!(
                deploy::extract(&backup, &output, &Settings::default()).is_err(),
                "{name}"
            );
            assert!(!output.exists());
            assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
        }
        let mut entry = ArchiveEntry::new_file("link");
        for attrs in [0x400, 0o120777 << 16, 0o010600 << 16] {
            entry.windows_attributes = attrs;
            assert!(validate_entry(&entry, Path::new("link"), deploy::ARCHIVE_LIMITS).is_err());
        }
    }

    #[test]
    fn seven_zip_limits_and_corruption_fail_before_publication() {
        let temp = TestDir::new("7z-limits");
        let source = temp.path().join("source");
        let backup = temp.path().join("backup.7z");
        let settings = Settings::default();
        fs::write(&source, b"contents").unwrap();
        FileManager::new(&source, &backup, &settings)
            .compress_container_filtered(ArchiveFormat::SevenZip, false, None, None)
            .unwrap();
        let output = temp.path().join("out");
        let limits = deploy::ARCHIVE_LIMITS;
        for limit in [
            ArchiveLimits {
                entries: 0,
                ..limits
            },
            ArchiveLimits {
                file_bytes: 3,
                ..limits
            },
            ArchiveLimits {
                total_bytes: 3,
                ..limits
            },
            ArchiveLimits {
                path_bytes: 3,
                ..limits
            },
            ArchiveLimits {
                path_depth: 0,
                ..limits
            },
        ] {
            assert!(extract(File::open(&backup).unwrap(), &output, limit).is_err());
            assert!(!output.exists());
        }
        let mut data = fs::read(&backup).unwrap();
        data[35] ^= 1;
        fs::write(&backup, data).unwrap();
        assert!(deploy::extract(&backup, &output, &settings).is_err());
        assert!(!output.exists());
        deploy::save_compressed_manifest_with_ignores(
            &source,
            &backup,
            None,
            ArchiveFormat::SevenZip,
            &[],
        )
        .unwrap();
        assert!(deploy::deploy(&backup, Some(&source), true, false, &settings).is_err());
        assert_eq!(fs::read(&source).unwrap(), b"contents");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 3);
    }
}
