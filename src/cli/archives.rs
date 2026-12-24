use super::ignore::{IgnoreArgs, print_ignore_summary};
use crate::error::AppError;
use crate::file_module::FileManager;
use crate::file_module::compress::{
    ArchiveFormat, CompressionMethod, CompressionPlan, CompressionPreset,
};
use crate::file_module::deploy;
use crate::file_module::ignore::{IgnoreMatcher, IgnoreOptions};
use crate::settings::Settings;
use clap::{Args, Subcommand, value_parser};
use std::path::PathBuf;

#[derive(Args)]
pub(super) struct CompressArgs {
    /// Source path
    src: PathBuf,

    /// Destination path
    dest: PathBuf,

    #[arg(long, help = "Compression method (gzip, zstd, lz4, xz, or bzip2)", value_parser = value_parser!(CompressionMethod))]
    method: Option<CompressionMethod>,

    #[arg(long, help = "Format (tar, zip, 7z, standalone). Plain .gz, .zst, .lz4, .xz and .bz2 suffixes select standalone by default.", value_parser = value_parser!(ArchiveFormat))]
    format: Option<ArchiveFormat>,

    /// Compression level (1-9, up to 12 for LZ4 or 22 for Zstandard)
    #[arg(long, group = "compression_tuning")]
    level: Option<u8>,

    /// Choose a compression preset for the selected codec
    #[arg(long, value_enum, group = "compression_tuning")]
    preset: Option<CompressionPreset>,

    /// Use the lowest level for speed
    #[arg(long, group = "compression_tuning")]
    fast: bool,

    /// Balance speed and size
    #[arg(long, group = "compression_tuning")]
    balanced: bool,

    /// Use the highest level (may require substantial memory)
    #[arg(long, group = "compression_tuning")]
    best: bool,

    /// Save portable metadata so this archive can be deployed later
    #[arg(long)]
    metadata: bool,

    #[command(flatten)]
    ignore: IgnoreArgs,
}

impl CompressArgs {
    fn selected_preset(&self) -> Option<CompressionPreset> {
        if self.fast {
            Some(CompressionPreset::Fast)
        } else if self.balanced {
            Some(CompressionPreset::Balanced)
        } else if self.best {
            Some(CompressionPreset::Best)
        } else {
            self.preset
        }
    }
}

#[derive(Subcommand)]
#[command(defer = true)]
pub(super) enum ArchiveCommand {
    /// Compress one file directly or create a tar, ZIP, or 7z archive
    Compress(CompressArgs),

    /// Password-encrypt a file or archive into a new Arkive file (.arkenc)
    Encrypt { src: PathBuf, dest: PathBuf },

    /// Decrypt a password-protected Arkive file into a new file
    Decrypt { src: PathBuf, dest: PathBuf },

    /// Extract an archive into a new directory or decompress a stream into a new file
    Extract {
        /// Archive or compressed file
        archive: PathBuf,
        /// New destination directory for archives, or filename for standalone streams
        destination: PathBuf,
    },

    /// Restore a backup to an explicit destination
    Deploy {
        /// Copied path, moved path, or compressed archive to restore
        backup: PathBuf,

        /// Destination to restore the backup into
        #[arg(long)]
        destination: Option<PathBuf>,

        /// Explicitly authorize using the path recorded in the backup metadata
        #[arg(long, conflicts_with = "destination")]
        use_recorded_destination: bool,

        /// Replace an existing destination
        #[arg(long)]
        force: bool,
    },
}

impl ArchiveCommand {
    pub(super) fn run(self, settings: &Settings) -> Result<(), AppError> {
        match self {
            ArchiveCommand::Compress(args) => handle_compress(args, settings),
            ArchiveCommand::Encrypt { src, dest } => {
                crate::encryption::encrypt(&src, &dest, settings.dry_run)
            }
            ArchiveCommand::Decrypt { src, dest } => {
                crate::encryption::decrypt(&src, &dest, settings.dry_run)
            }
            ArchiveCommand::Extract {
                archive,
                destination,
            } => {
                deploy::extract(&archive, &destination, settings)?;
                Ok(())
            }
            ArchiveCommand::Deploy {
                backup,
                destination,
                use_recorded_destination,
                force,
            } => {
                deploy::deploy(
                    &backup,
                    destination.as_deref(),
                    force,
                    use_recorded_destination,
                    settings,
                )?;
                Ok(())
            }
        }
    }
}

fn handle_compress(args: CompressArgs, settings: &Settings) -> Result<(), AppError> {
    let src = &args.src;
    let dest = &args.dest;
    let plan =
        CompressionPlan::resolve(dest, args.format, args.method, settings.compression_method)?
            .with_tuning(args.level, args.selected_preset())?;
    let original = std::fs::canonicalize(src)?;
    let matcher = IgnoreMatcher::build(src, &IgnoreOptions::from(args.ignore))?;
    let fm = FileManager::new(src, dest, settings);
    let (backup, ignored) = fm.compress_filtered(plan, settings.use_timestamp, Some(&matcher))?;
    print_ignore_summary(&ignored, settings);
    if args.metadata && !settings.dry_run {
        deploy::save_compressed_manifest_with_ignores(
            &original,
            &backup,
            plan.method(),
            plan.format(),
            matcher.descriptions(),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod compression_tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::Parser;

    #[test]
    fn preset_flags_match_named_presets() {
        for (name, preset) in [
            ("fast", CompressionPreset::Fast),
            ("balanced", CompressionPreset::Balanced),
            ("best", CompressionPreset::Best),
        ] {
            for flag in [format!("--{name}"), format!("--preset={name}")] {
                let cli =
                    Cli::try_parse_from(["arkive", "compress", &flag, "data", "data.gz"]).unwrap();
                let Command::Archive(ArchiveCommand::Compress(args)) = cli.command else {
                    unreachable!()
                };
                assert_eq!(args.selected_preset(), Some(preset));
            }
        }
    }

    #[test]
    fn presets_and_levels_are_mutually_exclusive() {
        for flags in [
            ["--fast", "--best"],
            ["--preset=balanced", "--fast"],
            ["--balanced", "--level=1"],
            ["--level=9", "--preset=best"],
        ] {
            let err = Cli::try_parse_from(
                ["arkive", "compress", "data", "data.gz"]
                    .into_iter()
                    .chain(flags),
            )
            .err()
            .unwrap();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }
}
