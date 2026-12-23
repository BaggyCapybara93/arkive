use std::path::Path;

use super::{ArchiveFormat, CompressionMethod, FileManagerError};

/// Resolve CLI and batch requests identically, including the codec used for
/// worker budgeting and the format recorded in deployment metadata.
#[derive(Debug, Clone, Copy)]
pub enum CompressionPlan {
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
        match format {
            ArchiveFormat::Zip | ArchiveFormat::SevenZip => {
                if method.is_some() {
                    return Err(FileManagerError::InvalidInput(
                        "Only tar and standalone files accept a compression method".into(),
                    ));
                }
                Ok(Self::Container(format))
            }
            ArchiveFormat::Tar => Ok(Self::Tar(method.unwrap_or(default_method))),
            ArchiveFormat::Standalone => {
                let codec = standalone.ok_or_else(|| FileManagerError::InvalidInput(
                    "Standalone destinations must end in .gz, .zst, .lz4, .xz, or .bz2 without a .tar prefix".into()
                ))?;
                if method.is_some_and(|requested| requested != codec) {
                    return Err(FileManagerError::InvalidInput(format!(
                        "Compression method does not match destination {destination:?}"
                    )));
                }
                Ok(Self::Standalone(codec))
            }
        }
    }

    pub fn method(self) -> Option<CompressionMethod> {
        match self {
            Self::Tar(method) | Self::Standalone(method) => Some(method),
            Self::Container(_) => None,
        }
    }

    pub fn format(self) -> ArchiveFormat {
        match self {
            Self::Tar(_) => ArchiveFormat::Tar,
            Self::Standalone(_) => ArchiveFormat::Standalone,
            Self::Container(format) => format,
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
