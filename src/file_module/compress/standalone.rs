use std::fs::{self, File};
use std::io;
use std::path::PathBuf;

use super::{
    CompressionMethod, FileManager, FileManagerError, add_timestamp_to_path,
    create_temp_file_sibling, default_zstd_workers, ensure_not_nested, write_encoded,
};
use crate::file_module::ops::{ensure_destination_absent, move_no_replace};

impl FileManager<'_> {
    pub(super) fn compress_standalone(
        &self,
        method: CompressionMethod,
        add_timestamp: bool,
        level: Option<u8>,
    ) -> Result<PathBuf, FileManagerError> {
        let _guard = self.acquire_lock();
        let source = &self.file_path;
        if !fs::symlink_metadata(source)?.is_file() {
            return Err(FileManagerError::InvalidInput(format!(
                "Standalone compression requires a regular file: {source:?}"
            )));
        }
        let target = if add_timestamp {
            add_timestamp_to_path(&self.file_dest)?
        } else {
            self.file_dest.clone()
        };
        ensure_not_nested(source, &target)?;
        ensure_destination_absent(&target)?;
        if self.settings.dry_run {
            println!("[DRY-RUN] Would compress {source:?} directly to {target:?} using {method:?}");
            return Ok(target);
        }
        let staged = create_temp_file_sibling(&target)?;
        let result = (|| {
            let mut input = File::open(source)?;
            let mut output = File::create(&staged)?;
            let workers = self
                .settings
                .zstd_workers
                .unwrap_or_else(default_zstd_workers);
            write_encoded(method, &mut output, workers, level, true, |encoder| {
                io::copy(&mut input, encoder)?;
                Ok(())
            })?;
            output.sync_all()?;
            drop(output);
            move_no_replace(&staged, &target)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&staged);
        }
        result.map(|()| target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_module::compress::{ArchiveFormat, CompressionPlan};
    use crate::settings::Settings;
    use crate::test::TestDir;

    #[test]
    fn standalone_respects_compound_extensions_and_explicit_choices() {
        let gzip = CompressionMethod::Gzip;
        for name in [
            "a.tar.gz",
            "a.tar.zst",
            "a.tar.bz2",
            "a.tar.lz4",
            "a.tar.xz",
            "a.tgz",
            "a.tzst",
            "a.tbz2",
        ] {
            let path = std::path::Path::new(name);
            assert_eq!(
                CompressionPlan::resolve(path, None, None, gzip)
                    .unwrap()
                    .format(),
                ArchiveFormat::Tar
            );
            assert!(
                CompressionPlan::resolve(path, Some(ArchiveFormat::Standalone), None, gzip)
                    .is_err()
            );
        }
        let path = std::path::Path::new("archive.XZ");
        let format = Some("standalone".parse().unwrap());
        assert_eq!(
            CompressionPlan::resolve(path, format, None, gzip)
                .unwrap()
                .method(),
            Some(CompressionMethod::Xz)
        );
        assert!(CompressionPlan::resolve(path, format, Some(gzip), gzip).is_err());
        assert!(CompressionPlan::resolve(path, None, Some(gzip), gzip).is_err());
    }

    #[test]
    fn standalone_preserves_existing_files_and_rejects_directories_even_in_preview() {
        let temp = TestDir::new("stream-source");
        let file = temp.path().join("source");
        let dest = temp.path().join("source.gz");
        fs::write(&file, b"source").unwrap();
        let plan = CompressionPlan::resolve(&dest, None, None, CompressionMethod::Gzip).unwrap();
        let preview = Settings {
            dry_run: true,
            ..Settings::default()
        };
        FileManager::new(&file, &dest, &preview)
            .compress_filtered(plan, false, None)
            .unwrap();
        assert!(!dest.exists());
        assert!(
            FileManager::new(temp.path(), &dest, &preview)
                .compress_filtered(plan, false, None)
                .is_err()
        );
        #[cfg(unix)]
        {
            let link = temp.path().join("link");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(
                FileManager::new(link, &dest, &preview)
                    .compress_filtered(plan, false, None)
                    .is_err()
            );
        }
        fs::write(&dest, b"keep").unwrap();
        let settings = Settings::default();
        let manager = FileManager::new(&file, &dest, &settings);
        assert!(manager.compress_filtered(plan, false, None).is_err());
        let (timestamped, _) = manager.compress_filtered(plan, true, None).unwrap();
        assert!(timestamped.is_file());
        assert_ne!(timestamped, dest);
        assert_eq!(fs::read(dest).unwrap(), b"keep");
    }
}
