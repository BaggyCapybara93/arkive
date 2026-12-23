use std::path::Path;

use super::{ArchiveFormat, CompressionMethod, FileManagerError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompressionPreset {
    Fast,
    Balanced,
    Best,
}

/// Resolve CLI and batch requests identically, including the codec used for
/// worker budgeting and the format recorded in deployment metadata.
#[derive(Debug, Clone, Copy)]
pub struct CompressionPlan {
    pub(super) target: CompressionTarget,
    level: Option<u8>,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum CompressionTarget {
    Tar(CompressionMethod),
    Standalone(CompressionMethod),
    Container(ArchiveFormat),
}

impl CompressionPlan {
    pub fn resolve(
        destination: &Path,
        format: Option<ArchiveFormat>,
        method: Option<CompressionMethod>,
        default_method: CompressionMethod,
    ) -> Result<Self, FileManagerError> {
        let standalone = standalone_method(destination);
        let format = format.unwrap_or(if standalone.is_some() {
            ArchiveFormat::Standalone
        } else {
            ArchiveFormat::Tar
        });
        let target = match format {
            ArchiveFormat::Zip | ArchiveFormat::SevenZip => {
                if method.is_some() {
                    return Err(FileManagerError::InvalidInput(
                        "Only tar and standalone files accept a compression method".into(),
                    ));
                }
                CompressionTarget::Container(format)
            }
            ArchiveFormat::Tar => CompressionTarget::Tar(method.unwrap_or(default_method)),
            ArchiveFormat::Standalone => {
                let codec = standalone.ok_or_else(|| FileManagerError::InvalidInput(
                    "Standalone destinations must end in .gz, .zst, .lz4, .xz, or .bz2 without a .tar prefix".into()
                ))?;
                if method.is_some_and(|requested| requested != codec) {
                    return Err(FileManagerError::InvalidInput(format!(
                        "Compression method does not match destination {destination:?}"
                    )));
                }
                CompressionTarget::Standalone(codec)
            }
        };
        Ok(Self {
            target,
            level: None,
        })
    }

    pub fn with_tuning(
        mut self,
        level: Option<u8>,
        preset: Option<CompressionPreset>,
    ) -> Result<Self, FileManagerError> {
        if level.is_some() && preset.is_some() {
            return Err(FileManagerError::InvalidInput(
                "Choose either a compression level or a preset".into(),
            ));
        }
        let max = match self.method() {
            Some(CompressionMethod::Zstd) => 22,
            Some(CompressionMethod::Lz4) => 12,
            _ => 9,
        };
        if let Some(requested) = level
            && !(1..=max).contains(&requested)
        {
            let codec = match self.target {
                CompressionTarget::Tar(method) | CompressionTarget::Standalone(method) => {
                    format!("{method:?}")
                }
                CompressionTarget::Container(ArchiveFormat::SevenZip) => "7z".into(),
                CompressionTarget::Container(_) => "ZIP".into(),
            };
            return Err(FileManagerError::InvalidInput(format!(
                "{codec} compression level must be between 1 and {max}, got {requested}"
            )));
        }
        self.level = match preset {
            Some(CompressionPreset::Fast) => Some(1),
            Some(CompressionPreset::Balanced) => Some(match self.target {
                CompressionTarget::Tar(CompressionMethod::Zstd)
                | CompressionTarget::Standalone(CompressionMethod::Zstd)
                | CompressionTarget::Container(ArchiveFormat::SevenZip) => 3,
                _ => 6,
            }),
            Some(CompressionPreset::Best) => Some(max),
            None => level,
        };
        Ok(self)
    }

    pub(super) fn level(self) -> Option<u8> {
        self.level
    }

    pub fn method(self) -> Option<CompressionMethod> {
        match self.target {
            CompressionTarget::Tar(method) | CompressionTarget::Standalone(method) => Some(method),
            CompressionTarget::Container(_) => None,
        }
    }

    pub fn format(self) -> ArchiveFormat {
        match self.target {
            CompressionTarget::Tar(_) => ArchiveFormat::Tar,
            CompressionTarget::Standalone(_) => ArchiveFormat::Standalone,
            CompressionTarget::Container(format) => format,
        }
    }
}

pub(in crate::file_module) fn standalone_method(path: &Path) -> Option<CompressionMethod> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    let (stem, suffix) = name.rsplit_once('.')?;
    if stem.ends_with(".tar") {
        return None;
    }
    match suffix {
        "gz" => Some(CompressionMethod::Gzip),
        "zst" => Some(CompressionMethod::Zstd),
        "lz4" => Some(CompressionMethod::Lz4),
        "xz" => Some(CompressionMethod::Xz),
        "bz2" => Some(CompressionMethod::Bzip2),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_module::{FileManager, deploy};
    use crate::settings::Settings;
    use crate::test::TestDir;
    use std::fs;

    #[test]
    fn compression_level_limits_follow_the_resolved_codec() {
        for (name, format, max) in [
            ("a.gz", None, 9),
            ("a.xz", None, 9),
            ("a.bz2", None, 9),
            ("a.lz4", None, 12),
            ("a.zst", None, 22),
            ("a.tar.zst", Some(ArchiveFormat::Tar), 22),
            ("a.zip", Some(ArchiveFormat::Zip), 9),
            ("a.7z", Some(ArchiveFormat::SevenZip), 9),
        ] {
            let plan =
                CompressionPlan::resolve(Path::new(name), format, None, CompressionMethod::Zstd)
                    .unwrap();
            assert_eq!(plan.level(), None);
            for level in [1, max] {
                assert_eq!(
                    plan.with_tuning(Some(level), None).unwrap().level(),
                    Some(level)
                );
            }
            for level in [0, max + 1] {
                assert!(
                    plan.with_tuning(Some(level), None).is_err(),
                    "{name}, level {level}"
                );
            }
        }
    }

    #[test]
    fn presets_follow_the_resolved_codec() {
        use CompressionPreset::{Balanced, Best, Fast};
        for (name, format, expected) in [
            ("a.gz", None, [1, 6, 9]),
            ("a.bz2", None, [1, 6, 9]),
            ("a.xz", None, [1, 6, 9]),
            ("a.lz4", None, [1, 6, 12]),
            ("a.zst", None, [1, 3, 22]),
            ("a.tar.zst", Some(ArchiveFormat::Tar), [1, 3, 22]),
            ("a.zip", Some(ArchiveFormat::Zip), [1, 6, 9]),
            ("a.7z", Some(ArchiveFormat::SevenZip), [1, 3, 9]),
        ] {
            let plan =
                CompressionPlan::resolve(Path::new(name), format, None, CompressionMethod::Zstd)
                    .unwrap();
            for (preset, level) in [Fast, Balanced, Best].into_iter().zip(expected) {
                let tuned = plan.with_tuning(None, Some(preset)).unwrap();
                assert_eq!(tuned.level(), Some(level), "{name} {preset:?}");
                assert_eq!(tuned.method(), plan.method());
                assert_eq!(tuned.format(), plan.format());
            }
        }
    }

    #[test]
    fn explicit_levels_round_trip_all_formats() {
        let temp = TestDir::new("compression-levels");
        let settings = Settings::default();
        let source = temp.path().join("data.txt");
        let bytes = b"level test".repeat(140_000);
        fs::write(&source, &bytes).unwrap();
        for (suffix, format, method, level) in [
            ("gz", None, None, 9),
            ("xz", None, None, 1),
            ("zst", None, None, 10),
            ("lz4", None, None, 12),
            ("bz2", None, None, 2),
            ("tar.lz4", None, Some(CompressionMethod::Lz4), 5),
            ("tar.bz2", None, Some(CompressionMethod::Bzip2), 2),
            ("zip", Some(ArchiveFormat::Zip), None, 7),
            ("7z", Some(ArchiveFormat::SevenZip), None, 1),
        ] {
            let dest = temp.path().join(format!("backup.{suffix}"));
            let target = temp.path().join(format!("out-{suffix}"));
            let plan = CompressionPlan::resolve(&dest, format, method, settings.compression_method)
                .unwrap()
                .with_tuning(Some(level), None)
                .unwrap();
            FileManager::new(&source, &dest, &settings)
                .compress_filtered(plan, false, None)
                .unwrap();
            if suffix.ends_with("bz2") {
                assert_eq!(&fs::read(&dest).unwrap()[..4], b"BZh2");
            }
            deploy::extract(&dest, &target, &settings).unwrap();
            let output = if plan.format() == ArchiveFormat::Standalone {
                target
            } else {
                target.join("data.txt")
            };
            assert_eq!(fs::read(output).unwrap(), bytes, "{suffix}");
        }
    }

    #[test]
    fn zip_levels_only_apply_to_deflated_files() {
        let stored = super::super::zip_options(Path::new("photo.png"), Some(9));
        assert_eq!(stored.get_compression_level(), None);
        let deflated = super::super::zip_options(Path::new("config.json"), Some(9));
        assert_eq!(deflated.get_compression_level(), Some(9));
    }
}
