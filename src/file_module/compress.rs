use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::file_module::add_timestamp_to_path;
use crate::file_module::error::FileManagerError;
use crate::file_module::ignore::{IgnoreMatcher, IgnoreStats};
use crate::file_module::ops::create_temp_file_sibling;
use crate::file_validation::handlers::{
    ensure_not_nested, valid_directory, validate_compress_path,
};

use super::manager::FileManager;

mod plan;
mod seven_zip;
mod standalone;
mod zip_buffer;
use plan::CompressionTarget;
pub(super) use plan::standalone_method;
pub use plan::{CompressionPlan, CompressionPreset};
use zip_buffer::ZipBuffer;

const ARCHIVE_COPY_BUFFER_BYTES: usize = 128 * 1024;
const MAX_ZSTD_WORKERS: usize = 4;

// Each archive also occupies its calling thread. Keep it in the CPU budget.
pub(crate) fn zstd_workers_for_budget(cpus: usize, concurrent_jobs: usize) -> u32 {
    let per_job = cpus.max(1) / concurrent_jobs.max(1);
    bounded_zstd_workers(per_job.saturating_sub(1))
}

pub(crate) fn bounded_zstd_workers(spare_cpus: usize) -> u32 {
    let workers = spare_cpus.min(MAX_ZSTD_WORKERS);
    if workers < 2 { 0 } else { workers as u32 }
}

fn default_zstd_workers() -> u32 {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    zstd_workers_for_budget(cpus, 1)
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompressionMethod {
    Gzip,
    Zstd,
    Lz4,
    Xz,
    Bzip2,
}

/// Container used for a compressed backup. Older manifests default to tar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArchiveFormat {
    #[default]
    Tar,
    Zip,
    #[serde(rename = "7z")]
    SevenZip,
    Standalone,
}

impl FromStr for ArchiveFormat {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "tar" => Ok(ArchiveFormat::Tar),
            "zip" => Ok(ArchiveFormat::Zip),
            "7z" => Ok(ArchiveFormat::SevenZip),
            "standalone" => Ok(ArchiveFormat::Standalone),
            _ => Err(format!(
                "Invalid archive format: {s}. Use 'tar', 'zip', '7z', or 'standalone'."
            )),
        }
    }
}

impl FromStr for CompressionMethod {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "gzip" | "gz" => Ok(CompressionMethod::Gzip),
            "zstd" | "zst" => Ok(CompressionMethod::Zstd),
            "lz4" => Ok(CompressionMethod::Lz4),
            "xz" => Ok(CompressionMethod::Xz),
            "bzip2" | "bz2" => Ok(CompressionMethod::Bzip2),
            _ => Err(format!(
                "Invalid compression method: {}. Use 'gzip', 'zstd', 'lz4', 'xz', or 'bzip2'.",
                s
            )),
        }
    }
}

fn write_compressed_tar<W: Write>(
    method: CompressionMethod,
    output: W,
    zstd_workers: u32,
    level: Option<u8>,
    append: impl FnOnce(&mut tar::Builder<&mut dyn Write>) -> Result<(), FileManagerError>,
) -> Result<(), FileManagerError> {
    write_encoded(method, output, zstd_workers, level, false, |writer| {
        let mut tar = tar::Builder::new(writer);
        append(&mut tar)?;
        tar.finish()?;
        Ok(())
    })
}

// Finish every codec before publication. Standalone streams also enable the
// optional integrity checks available in Zstandard and LZ4.
fn write_encoded<W: Write>(
    method: CompressionMethod,
    output: W,
    zstd_workers: u32,
    level: Option<u8>,
    checksum: bool,
    write_content: impl FnOnce(&mut dyn Write) -> Result<(), FileManagerError>,
) -> Result<(), FileManagerError> {
    match method {
        CompressionMethod::Gzip => {
            let mut encoder = flate2::write::GzEncoder::new(
                output,
                flate2::Compression::new(level.unwrap_or(6).into()),
            );
            write_content(&mut encoder)?;
            encoder.finish()?;
        }
        CompressionMethod::Zstd => {
            let mut encoder = zstd::Encoder::new(output, level.unwrap_or(3).into())?;
            encoder.include_checksum(checksum)?;
            // Ultra levels have a large per-worker memory cost.
            if zstd_workers > 0 && level.is_none_or(|value| value < 20) {
                encoder.multithread(zstd_workers)?;
            }
            write_content(&mut encoder)?;
            encoder.finish()?;
        }
        CompressionMethod::Lz4 => {
            if let Some(level) = level {
                // lz4_flex has no level control. Use liblz4 for explicitly tuned frames.
                let mut encoder = lz4::EncoderBuilder::new()
                    .level(level.into())
                    .block_mode(lz4::BlockMode::Independent)
                    .block_size(lz4::BlockSize::Max1MB)
                    .block_checksum(lz4::liblz4::BlockChecksum::NoBlockChecksum)
                    .checksum(if checksum {
                        lz4::ContentChecksum::ChecksumEnabled
                    } else {
                        lz4::ContentChecksum::NoChecksum
                    })
                    .build(output)?;
                write_content(&mut encoder)?;
                let (_, result) = encoder.finish();
                result?;
            } else {
                let frame = lz4_flex::frame::FrameInfo::new()
                    .block_size(lz4_flex::frame::BlockSize::Max1MB)
                    .content_checksum(checksum);
                let mut encoder = lz4_flex::frame::FrameEncoder::with_frame_info(frame, output);
                write_content(&mut encoder)?;
                encoder.finish().map_err(std::io::Error::from)?;
            }
        }
        CompressionMethod::Xz => {
            let mut encoder = xz2::write::XzEncoder::new(output, level.unwrap_or(6).into());
            write_content(&mut encoder)?;
            encoder.finish()?;
        }
        CompressionMethod::Bzip2 => {
            let mut encoder = bzip2::write::BzEncoder::new(
                output,
                bzip2::Compression::new(level.unwrap_or(6).into()),
            );
            write_content(&mut encoder)?;
            encoder.finish()?;
        }
    }
    Ok(())
}

impl<'a> FileManager<'a> {
    pub fn compress_filtered(
        &self,
        plan: CompressionPlan,
        add_timestamp: bool,
        matcher: Option<&IgnoreMatcher>,
    ) -> Result<(std::path::PathBuf, IgnoreStats), FileManagerError> {
        let level = plan.level();
        if let Some(level) = level
            && (self.settings.verbose || self.settings.dry_run)
        {
            println!("Compression level: {level}");
        }
        match plan.target {
            CompressionTarget::Tar(method) => {
                self.compress_path_filtered(method, add_timestamp, matcher, level)
            }
            CompressionTarget::Standalone(method) => {
                let output = self.compress_standalone(method, add_timestamp, level)?;
                Ok((output, IgnoreStats::default()))
            }
            CompressionTarget::Container(format) => {
                self.compress_container_filtered(format, add_timestamp, matcher, level)
            }
        }
    }

    #[cfg(test)]
    pub fn compress_path(
        &self,
        method: CompressionMethod,
        add_timestamp: bool,
    ) -> Result<std::path::PathBuf, FileManagerError> {
        self.compress_path_filtered(method, add_timestamp, None, None)
            .map(|(path, _)| path)
    }

    pub fn compress_path_filtered(
        &self,
        method: CompressionMethod,
        add_timestamp: bool,
        matcher: Option<&IgnoreMatcher>,
        level: Option<u8>,
    ) -> Result<(std::path::PathBuf, IgnoreStats), FileManagerError> {
        let _guard = self.acquire_lock();
        let matcher = matcher.filter(|matcher| !matcher.is_empty());
        let mut ignore_stats = IgnoreStats::default();
        let src = self.file_path.as_path();
        let dst = self.file_dest.as_path();

        // Ensure destination is valid for compression
        validate_compress_path(dst, method)?;

        if src.is_dir() {
            valid_directory(src)?;
        }

        // Add timestamp to destination if requested
        let final_dst = if add_timestamp {
            add_timestamp_to_path(dst)?
        } else {
            dst.to_path_buf()
        };

        ensure_not_nested(src, &final_dst)?;

        if self.settings.dry_run {
            if self.settings.verbose {
                println!(
                    "[DRY-RUN] Would compress {:?} to {:?} using {:?}",
                    src, final_dst, method
                );
            }
            return Ok((final_dst, ignore_stats));
        }

        let staging = create_temp_file_sibling(&final_dst)?;
        let result = (|| {
            let file = fs::File::create(&staging)?;
            write_compressed_tar(
                method,
                file,
                self.settings
                    .zstd_workers
                    .unwrap_or_else(default_zstd_workers),
                level,
                |tar| {
                    if src.is_dir() {
                        let src_name = src.file_name().ok_or_else(|| {
                            FileManagerError::InvalidInput("Invalid directory name".into())
                        })?;
                        tar.append_dir(src_name, src)?;
                        append_directory_filtered(
                            tar,
                            src,
                            std::path::Path::new(src_name),
                            matcher,
                            &mut ignore_stats,
                        )?;
                    } else {
                        let name = src.file_name().ok_or_else(|| {
                            FileManagerError::InvalidInput("Invalid file name".into())
                        })?;
                        tar.append_path_with_name(src, name)?;
                    }

                    Ok(())
                },
            )?;
            fs::rename(&staging, &final_dst)?;
            Ok(())
        })();

        if result.is_err() {
            let _ = fs::remove_file(&staging);
        }

        result.map(|()| (final_dst, ignore_stats))
    }

    /// ZIP and 7z share portable path checks, filtering and staged publication.
    pub fn compress_container_filtered(
        &self,
        format: ArchiveFormat,
        add_timestamp: bool,
        matcher: Option<&IgnoreMatcher>,
        level: Option<u8>,
    ) -> Result<(std::path::PathBuf, IgnoreStats), FileManagerError> {
        let _guard = self.acquire_lock();
        let matcher = matcher.filter(|matcher| !matcher.is_empty());
        let mut ignore_stats = IgnoreStats::default();
        let src = self.file_path.as_path();
        let dst = self.file_dest.as_path();

        let label = match format {
            ArchiveFormat::Zip => {
                crate::file_validation::handlers::validate_zip_path(dst)?;
                "ZIP"
            }
            ArchiveFormat::SevenZip => {
                if !dst
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("7z"))
                {
                    return Err(FileManagerError::InvalidInput(format!(
                        "7z destinations must use the .7z extension: {dst:?}"
                    )));
                }
                "7z"
            }
            ArchiveFormat::Tar | ArchiveFormat::Standalone => {
                return Err(FileManagerError::InvalidInput("Expected ZIP or 7z".into()));
            }
        };
        let source_metadata = fs::symlink_metadata(src)?;
        if source_metadata.file_type().is_symlink() {
            return Err(FileManagerError::InvalidInput(format!(
                "{label} source must not be a symbolic link: {src:?}"
            )));
        }
        if source_metadata.is_dir() {
            valid_directory(src)?;
        } else if !source_metadata.is_file() {
            return Err(FileManagerError::InvalidInput(format!(
                "{label} source must be a regular file or directory: {src:?}"
            )));
        }

        let final_dst = if add_timestamp {
            add_timestamp_to_path(dst)?
        } else {
            dst.to_path_buf()
        };
        ensure_not_nested(src, &final_dst)?;

        if self.settings.dry_run {
            if self.settings.verbose {
                println!("[DRY-RUN] Would create {label} archive {final_dst:?} from {src:?}");
            }
            return Ok((final_dst, ignore_stats));
        }

        let staging = create_temp_file_sibling(&final_dst)?;
        let result = (|| {
            let file = fs::File::create(&staging)?;
            let root = src
                .file_name()
                .ok_or_else(|| FileManagerError::InvalidInput("Missing source name".into()))?;
            let mut writer = match format {
                ArchiveFormat::Zip => ContainerWriter::Zip {
                    archive: Box::new(zip::ZipWriter::new(ZipBuffer::new(
                        file,
                        ARCHIVE_COPY_BUFFER_BYTES,
                    ))),
                    buffer: vec![0; ARCHIVE_COPY_BUFFER_BYTES],
                    level,
                },
                ArchiveFormat::SevenZip => {
                    ContainerWriter::SevenZip(seven_zip::Writer::new(file, level.unwrap_or(3))?)
                }
                ArchiveFormat::Tar | ArchiveFormat::Standalone => unreachable!(),
            };
            writer.append(
                src,
                Path::new(root),
                source_metadata.is_dir(),
                matcher,
                &mut ignore_stats,
            )?;
            writer.finish()?;
            fs::rename(&staging, &final_dst)?;
            Ok(())
        })();

        if result.is_err() {
            let _ = fs::remove_file(&staging);
        }

        result.map(|()| (final_dst, ignore_stats))
    }

    #[cfg(test)]
    pub fn compress_zip_path(
        &self,
        add_timestamp: bool,
    ) -> Result<std::path::PathBuf, FileManagerError> {
        self.compress_container_filtered(ArchiveFormat::Zip, add_timestamp, None, None)
            .map(|(path, _)| path)
    }
}

fn zip_error(error: zip::result::ZipError) -> FileManagerError {
    FileManagerError::InvalidInput(format!("ZIP archive error: {error}"))
}

fn zip_options(source: &Path, level: Option<u8>) -> zip::write::SimpleFileOptions {
    let extension = source
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let method = if matches!(
        extension.as_str(),
        "jpg"
            | "jpeg"
            | "png"
            | "gif"
            | "webp"
            | "avif"
            | "mp4"
            | "m4v"
            | "mov"
            | "mkv"
            | "webm"
            | "mp3"
            | "m4a"
            | "aac"
            | "ogg"
            | "flac"
            | "zip"
            | "gz"
            | "zst"
            | "lz4"
            | "xz"
            | "bz2"
            | "7z"
            | "rar"
            | "pdf"
    ) {
        zip::CompressionMethod::Stored
    } else {
        zip::CompressionMethod::Deflated
    };
    let options = zip::write::SimpleFileOptions::default().compression_method(method);
    if method == zip::CompressionMethod::Deflated {
        options.compression_level(level.map(i64::from))
    } else {
        options
    }
}

fn portable_entry_name(path: &Path) -> Result<String, FileManagerError> {
    let mut names = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(name) => names.push(name.to_str().ok_or_else(|| {
                FileManagerError::InvalidInput(format!(
                    "Portable archive paths must be valid UTF-8: {path:?}"
                ))
            })?),
            _ => {
                return Err(FileManagerError::InvalidInput(format!(
                    "Portable archive path must be a relative descendant: {path:?}"
                )));
            }
        }
    }
    if names.is_empty() {
        return Err(FileManagerError::InvalidInput(
            "Portable archive path must not be empty".into(),
        ));
    }
    if names.iter().any(|name| name.contains('\\')) {
        return Err(FileManagerError::InvalidInput(format!(
            "Portable archive paths must not contain backslashes: {path:?}"
        )));
    }
    Ok(names.join("/"))
}

enum ContainerWriter {
    Zip {
        archive: Box<zip::ZipWriter<ZipBuffer<fs::File>>>,
        buffer: Vec<u8>,
        level: Option<u8>,
    },
    SevenZip(seven_zip::Writer),
}

impl ContainerWriter {
    fn finish(self) -> Result<(), FileManagerError> {
        match self {
            Self::Zip { archive, .. } => archive.finish().map_err(zip_error)?.flush()?,
            Self::SevenZip(writer) => writer.finish()?,
        }
        Ok(())
    }

    fn append(
        &mut self,
        source: &Path,
        archive_path: &Path,
        directory: bool,
        matcher: Option<&IgnoreMatcher>,
        stats: &mut IgnoreStats,
    ) -> Result<(), FileManagerError> {
        let name = portable_entry_name(archive_path)?;
        match self {
            Self::Zip { archive, .. } if directory => {
                archive
                    .add_directory(format!("{name}/"), zip_options(source, None))
                    .map_err(zip_error)?;
            }
            Self::Zip {
                archive,
                buffer,
                level,
            } => {
                let mut source_file = fs::File::open(source)?;
                archive
                    .start_file(name, zip_options(source, *level))
                    .map_err(zip_error)?;
                loop {
                    let count = match source_file.read(buffer) {
                        Ok(count) => count,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => return Err(error.into()),
                    };
                    if count == 0 {
                        break;
                    }
                    archive.write_all(&buffer[..count])?;
                }
            }
            Self::SevenZip(writer) => writer.append(source, &name, directory)?,
        }
        if !directory {
            return Ok(());
        }
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                return Err(FileManagerError::InvalidInput(format!(
                    "Archive source must not contain symbolic links: {path:?}"
                )));
            }
            if let Some(matcher) = matcher
                && matcher.excludes_entry(&entry, &path, file_type.is_dir())?
            {
                stats.record(&path)?;
                continue;
            }

            let destination = archive_path.join(entry.file_name());
            if !file_type.is_dir() && !file_type.is_file() {
                return Err(FileManagerError::InvalidInput(format!(
                    "Archive source must contain only regular files and directories: {path:?}"
                )));
            }
            self.append(&path, &destination, file_type.is_dir(), matcher, stats)?;
        }
        Ok(())
    }
}

fn append_directory_filtered<W: Write>(
    archive: &mut tar::Builder<W>,
    source: &std::path::Path,
    archive_path: &std::path::Path,
    matcher: Option<&IgnoreMatcher>,
    stats: &mut IgnoreStats,
) -> Result<(), FileManagerError> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if let Some(matcher) = matcher
            && matcher.excludes_entry(&entry, &path, file_type.is_dir())?
        {
            stats.record(&path)?;
            continue;
        }

        let destination = archive_path.join(entry.file_name());
        if file_type.is_dir() {
            archive.append_dir(&destination, &path)?;
            append_directory_filtered(archive, &path, &destination, matcher, stats)?;
        } else if file_type.is_file() {
            // Avoid tar's second path lookup. Check the opened handle in case
            // the file changed type between reading the directory and opening it.
            let mut options = fs::OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            let mut file = options.open(&path)?;
            if !file.metadata()?.is_file() {
                return Err(FileManagerError::InvalidInput(format!(
                    "Archive source changed type: {path:?}"
                )));
            }
            archive.append_file(&destination, &mut file)?;
        } else {
            archive.append_path_with_name(&path, &destination)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ArchiveFormat, CompressionMethod, FileManager};
    use crate::settings::Settings;
    use crate::test::TestDir;
    use bzip2::read::BzDecoder;
    use flate2::read::GzDecoder;
    use lz4_flex::frame::FrameDecoder;
    use std::fs::File;
    use xz2::read::XzDecoder;

    #[test]
    fn zstd_worker_budget_reserves_capacity_for_batch_jobs() {
        use super::zstd_workers_for_budget;
        assert_eq!(zstd_workers_for_budget(1, 1), 0);
        assert_eq!(zstd_workers_for_budget(2, 1), 0);
        assert_eq!(zstd_workers_for_budget(3, 1), 2);
        assert_eq!(zstd_workers_for_budget(16, 1), 4);
        assert_eq!(zstd_workers_for_budget(8, 4), 0);
        assert_eq!(zstd_workers_for_budget(16, 4), 3);
        for cpus in 1..65 {
            for jobs in 1..=cpus {
                let workers = zstd_workers_for_budget(cpus, jobs) as usize;
                assert!(workers <= 4);
                assert!(jobs * (workers + 1) <= cpus);
            }
        }
    }

    #[test]
    fn zstd_worker_modes_round_trip_large_archive() {
        use std::io::Read;
        let data: Vec<u8> = (0..5_000_000)
            .map(|i| ((i * 31 + i / 251) % 256) as u8)
            .collect();
        for workers in [0, 2, 4] {
            let mut compressed = Vec::new();
            super::write_compressed_tar(
                CompressionMethod::Zstd,
                &mut compressed,
                workers,
                None,
                |tar| {
                    let mut header = tar::Header::new_gnu();
                    header.set_size(data.len() as u64);
                    header.set_mode(0o644);
                    header.set_cksum();
                    tar.append_data(&mut header, "data", data.as_slice())?;
                    Ok(())
                },
            )
            .unwrap();
            let decoder = zstd::Decoder::new(compressed.as_slice()).unwrap();
            let mut archive = tar::Archive::new(decoder);
            let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
            let mut restored = Vec::new();
            entry.read_to_end(&mut restored).unwrap();
            assert_eq!(restored, data, "workers={workers}");
        }
    }

    #[test]
    fn codec_finalization_errors_are_reported() {
        use std::cell::Cell;
        use std::io::{self, Write};
        use std::rc::Rc;

        struct FailingWriter(Rc<Cell<bool>>);
        impl Write for FailingWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.0.get() {
                    Err(io::Error::other("final write failed"))
                } else {
                    Ok(bytes.len())
                }
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        for (method, workers) in [
            (CompressionMethod::Gzip, 0),
            (CompressionMethod::Zstd, 0),
            (CompressionMethod::Zstd, 2),
            (CompressionMethod::Lz4, 0),
            (CompressionMethod::Xz, 0),
            (CompressionMethod::Bzip2, 0),
        ] {
            let fail = Rc::new(Cell::new(false));
            let result = super::write_compressed_tar(
                method,
                FailingWriter(fail.clone()),
                workers,
                None,
                |tar| {
                    tar.finish()?;
                    fail.set(true);
                    Ok(())
                },
            );
            assert!(result.is_err(), "{method:?} ignored finalization error");
        }
    }

    #[test]
    fn bzip2_aliases_parse_to_bzip2() {
        assert_eq!(
            "bzip2".parse::<CompressionMethod>().unwrap(),
            CompressionMethod::Bzip2
        );
        assert_eq!(
            "bz2".parse::<CompressionMethod>().unwrap(),
            CompressionMethod::Bzip2
        );
    }

    #[test]
    fn archive_formats_parse() {
        assert_eq!("tar".parse::<ArchiveFormat>().unwrap(), ArchiveFormat::Tar);
        assert_eq!("zip".parse::<ArchiveFormat>().unwrap(), ArchiveFormat::Zip);
    }

    #[test]
    fn filtered_archives_agree_on_patterns_sizes_and_includes() {
        use crate::file_module::ignore::{IgnoreMatcher, IgnoreOptions};
        let temp = TestDir::new("archive-ignore");
        let source = temp.path().join("source");
        let sub = source.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        for (name, size) in [
            ("drop.bin", 5),
            ("keep.bin", 4),
            ("save.bin", 7),
            ("drop.tmp", 1),
        ] {
            std::fs::write(sub.join(name), vec![0; size]).unwrap();
        }
        let settings = Settings::default();
        let tar = temp.path().join("out.tar.gz");
        let zip = temp.path().join("out.zip");
        for (excludes, limit) in [
            (vec!["*.tmp", "drop.bin"], None),
            (vec!["*.tmp", "sub/*.bin :size > 4B"], None),
            (vec!["*.tmp"], Some("4B".to_owned())),
        ] {
            let matcher = IgnoreMatcher::build(
                &source,
                &IgnoreOptions {
                    no_local: true,
                    no_global: true,
                    excludes: excludes.into_iter().map(String::from).collect(),
                    includes: vec!["sub/save.bin".into()],
                    exclude_larger_than: limit,
                    ..IgnoreOptions::default()
                },
            )
            .unwrap();
            let (_, tar_stats) = FileManager::new(&source, &tar, &settings)
                .compress_path_filtered(CompressionMethod::Gzip, false, Some(&matcher), None)
                .unwrap();
            let (_, zip_stats) = FileManager::new(&source, &zip, &settings)
                .compress_container_filtered(ArchiveFormat::Zip, false, Some(&matcher), None)
                .unwrap();
            let seven = temp.path().join("out.7z");
            let (_, seven_stats) = FileManager::new(&source, &seven, &settings)
                .compress_container_filtered(ArchiveFormat::SevenZip, false, Some(&matcher), None)
                .unwrap();
            for stats in [tar_stats, zip_stats, seven_stats] {
                assert_eq!((stats.entries, stats.bytes), (2, 6));
            }
            let mut archive = tar::Archive::new(GzDecoder::new(File::open(&tar).unwrap()));
            let mut files = Vec::new();
            for entry in archive.entries().unwrap() {
                let entry = entry.unwrap();
                if entry.header().entry_type().is_file() {
                    files.push(entry.path().unwrap().into_owned());
                }
            }
            files.sort();
            let expected = ["source/sub/keep.bin", "source/sub/save.bin"];
            assert_eq!(files, expected.map(std::path::PathBuf::from));
            let archive = zip::ZipArchive::new(File::open(&zip).unwrap()).unwrap();
            let mut names: Vec<_> = archive
                .file_names()
                .filter(|name| !name.ends_with('/'))
                .collect();
            names.sort();
            assert_eq!(names, expected);
            let archive = sevenz_rust2::Archive::open(&seven).unwrap();
            let mut names: Vec<_> = archive
                .files
                .iter()
                .filter(|f| !f.is_directory())
                .map(|f| f.name())
                .collect();
            names.sort();
            assert_eq!(names, expected);
        }
    }

    #[test]
    fn zip_compression_stores_known_precompressed_formats() {
        let temp = TestDir::new("zip-compression-heuristics");
        let source = temp.path().join("bundle");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("photo.PNG"), b"already compressed").unwrap();
        std::fs::write(source.join("notes.txt"), b"plain text").unwrap();
        let destination = temp.path().join("bundle.zip");
        FileManager::new(&source, &destination, &Settings::default())
            .compress_zip_path(false)
            .unwrap();
        let mut archive = zip::ZipArchive::new(File::open(destination).unwrap()).unwrap();
        assert_eq!(
            archive.by_name("bundle/photo.PNG").unwrap().compression(),
            zip::CompressionMethod::Stored
        );
        assert_eq!(
            archive.by_name("bundle/notes.txt").unwrap().compression(),
            zip::CompressionMethod::Deflated
        );
    }

    #[test]
    fn failed_compression_preserves_existing_archive() {
        let temp = TestDir::new("compress-rollback");
        let source = temp.path().join("missing");
        let destination = temp.path().join("backup.tar.gz");
        std::fs::write(&destination, b"keep me").unwrap();

        let settings = Settings::default();
        let result = FileManager::new(&source, &destination, &settings)
            .compress_path(CompressionMethod::Gzip, false);

        assert!(result.is_err());
        assert_eq!(std::fs::read(destination).unwrap(), b"keep me");
    }

    #[test]
    fn successful_compression_installs_a_valid_archive() {
        let temp = TestDir::new("compress-success");
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("backup.tar.gz");
        std::fs::write(&source, b"archive me").unwrap();

        let settings = Settings::default();
        FileManager::new(&source, &destination, &settings)
            .compress_path(CompressionMethod::Gzip, false)
            .unwrap();

        let file = File::open(destination).unwrap();
        let mut archive = tar::Archive::new(GzDecoder::new(file));
        let mut entries = archive.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap(), std::path::Path::new("source.txt"));
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut contents).unwrap();
        assert_eq!(contents, b"archive me");
        assert!(entries.next().is_none());
    }

    #[test]
    fn lz4_compression_installs_a_valid_archive() {
        let temp = TestDir::new("compress-lz4-success");
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("backup.tar.lz4");
        std::fs::write(&source, b"archive me quickly").unwrap();

        let settings = Settings::default();
        FileManager::new(&source, &destination, &settings)
            .compress_path(CompressionMethod::Lz4, false)
            .unwrap();

        let file = File::open(destination).unwrap();
        let mut archive = tar::Archive::new(FrameDecoder::new(file));
        let mut entries = archive.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap(), std::path::Path::new("source.txt"));
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut contents).unwrap();
        assert_eq!(contents, b"archive me quickly");
        assert!(entries.next().is_none());
    }

    #[test]
    fn xz_compression_installs_a_valid_archive() {
        let temp = TestDir::new("compress-xz-success");
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("backup.tar.xz");
        std::fs::write(&source, b"archive me compactly").unwrap();

        let settings = Settings::default();
        FileManager::new(&source, &destination, &settings)
            .compress_path(CompressionMethod::Xz, false)
            .unwrap();

        let file = File::open(destination).unwrap();
        let mut archive = tar::Archive::new(XzDecoder::new(file));
        let mut entries = archive.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap(), std::path::Path::new("source.txt"));
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut contents).unwrap();
        assert_eq!(contents, b"archive me compactly");
        assert!(entries.next().is_none());
    }

    #[test]
    fn bzip2_compression_installs_a_valid_archive() {
        let temp = TestDir::new("compress-bzip2-success");
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("backup.tar.bz2");
        std::fs::write(&source, b"archive me compatibly").unwrap();

        let settings = Settings::default();
        FileManager::new(&source, &destination, &settings)
            .compress_path(CompressionMethod::Bzip2, false)
            .unwrap();

        let file = File::open(destination).unwrap();
        let mut archive = tar::Archive::new(BzDecoder::new(file));
        let mut entries = archive.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap(), std::path::Path::new("source.txt"));
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut contents).unwrap();
        assert_eq!(contents, b"archive me compatibly");
        assert!(entries.next().is_none());
    }

    #[test]
    fn zip_compression_installs_a_valid_archive() {
        let temp = TestDir::new("compress-zip-success");
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("backup.zip");
        std::fs::write(&source, b"archive me portably").unwrap();

        let settings = Settings::default();
        FileManager::new(&source, &destination, &settings)
            .compress_zip_path(false)
            .unwrap();

        let file = File::open(destination).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let mut entry = archive.by_name("source.txt").unwrap();
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut contents).unwrap();
        assert_eq!(contents, b"archive me portably");
    }

    #[test]
    fn compression_rejects_archive_inside_source_directory() {
        let temp = TestDir::new("compress-nested");
        let source = temp.path().join("source");
        let destination = source.join("backup.tar.gz");
        std::fs::create_dir(&source).unwrap();

        let settings = Settings::default();
        let result = FileManager::new(&source, &destination, &settings)
            .compress_path(CompressionMethod::Gzip, false);

        assert!(result.is_err());
        assert!(!destination.exists());
    }
}
