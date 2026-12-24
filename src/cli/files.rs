use super::ignore::{IgnoreArgs, print_ignore_summary};
use crate::error::AppError;
use crate::file_module::FileManager;
use crate::file_module::deploy::{self, BackupKind};
use crate::file_module::ignore::{IgnoreMatcher, IgnoreOptions};
use crate::file_module::organize;
use crate::settings::Settings;
use clap::{Args, Subcommand};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
#[command(defer = true)]
pub(super) enum OrganizeCommand {
    /// Move regular files into extension-named folders
    ByExtension {
        /// Directory whose immediate files will be organized
        path: PathBuf,
        /// Write .arkive-folder.json in each destination folder
        #[arg(long)]
        folder_metadata: bool,
    },
    /// Reverse an organize run using its saved manifest
    Undo {
        /// .arkive-organize-*.json manifest printed by the run
        manifest: PathBuf,
    },
}

impl OrganizeCommand {
    pub(super) fn run(self, settings: &Settings) -> Result<(), AppError> {
        match self {
            OrganizeCommand::ByExtension {
                path,
                folder_metadata,
            } => {
                organize::by_extension(&path, folder_metadata, settings)?;
                Ok(())
            }
            OrganizeCommand::Undo { manifest } => {
                organize::undo(&manifest, settings)?;
                Ok(())
            }
        }
    }
}

#[derive(Subcommand)]
#[command(defer = true)]
pub(super) enum TransferCommand {
    /// Move a file or directory
    Move {
        /// Source path
        src: PathBuf,

        /// Destination path
        dest: PathBuf,
        #[arg(long, help = "Move directories recursively")]
        recursive: bool,

        /// Save portable metadata so this backup can be deployed later
        #[arg(long)]
        metadata: bool,

        #[command(flatten)]
        ignore: IgnoreArgs,
    },

    /// Copy a file or directory
    Copy {
        /// Source path
        src: PathBuf,

        /// Destination path
        dest: PathBuf,

        #[arg(long, help = "Copy directories recursively")]
        recursive: bool,

        /// Save portable metadata so this backup can be deployed later
        #[arg(long)]
        metadata: bool,

        #[command(flatten)]
        ignore: IgnoreArgs,
    },
}

impl TransferCommand {
    pub(super) fn run(self, settings: &Settings) -> Result<(), AppError> {
        match self {
            TransferCommand::Move {
                src,
                dest,
                recursive,
                metadata,
                ignore,
            } => handle_move(&src, &dest, recursive, metadata, ignore, settings),
            TransferCommand::Copy {
                src,
                dest,
                recursive,
                metadata,
                ignore,
            } => handle_copy(&src, &dest, recursive, metadata, ignore, settings),
        }
    }
}

fn handle_move(
    src: &Path,
    dest: &Path,
    recursive: bool,
    metadata: bool,
    ignore_args: IgnoreArgs,
    settings: &Settings,
) -> Result<(), AppError> {
    let original = std::fs::canonicalize(src)?;
    let matcher = IgnoreMatcher::build(src, &IgnoreOptions::from(ignore_args))?;
    let fm = FileManager::new(src, dest, settings);
    let mut partial_move = false;
    let backup = if recursive {
        let (backup, ignored) =
            fm.copy_path_filtered(true, settings.use_timestamp, Some(&matcher))?;
        if !settings.dry_run {
            if ignored.entries == 0 {
                fm.delete_path(src, true, false)?;
            } else {
                partial_move = true;
                matcher.remove_included_sources(src)?;
            }
        }
        print_ignore_summary(&ignored, settings);
        backup
    } else {
        fm.move_path()?
    };
    if metadata && !settings.dry_run {
        deploy::save_manifest_with_ignores(
            &original,
            &backup,
            BackupKind::Move,
            None,
            matcher.descriptions(),
            partial_move,
        )?;
    }
    Ok(())
}

fn handle_copy(
    src: &Path,
    dest: &Path,
    recursive: bool,
    metadata: bool,
    ignore_args: IgnoreArgs,
    settings: &Settings,
) -> Result<(), AppError> {
    let original = std::fs::canonicalize(src)?;
    let matcher = IgnoreMatcher::build(src, &IgnoreOptions::from(ignore_args))?;
    let fm = FileManager::new(src, dest, settings);
    let (backup, ignored) =
        fm.copy_path_filtered(recursive, settings.use_timestamp, Some(&matcher))?;
    print_ignore_summary(&ignored, settings);
    if metadata && !settings.dry_run {
        deploy::save_manifest_with_ignores(
            &original,
            &backup,
            BackupKind::Copy,
            None,
            matcher.descriptions(),
            false,
        )?;
    }
    Ok(())
}

#[derive(Args)]
pub(super) struct RenameArgs {
    /// Source path or directory to rename
    name: PathBuf,

    /// New name for a single item, or a rename template such as "prefix-{name}{ext}" for bulk rename
    new_name: Option<PathBuf>,

    /// Pattern to match file or directory names (supports glob patterns like *.log, *.txt, or specific names)
    #[arg(short, long)]
    pattern: Option<String>,

    /// Extension to match (e.g., .log, .txt)
    #[arg(short, long, conflicts_with = "pattern")]
    extension: Option<String>,

    /// Rename matching files and folders recursively
    #[arg(long, help = "Rename matching files and folders recursively")]
    recursive: bool,
}

impl RenameArgs {
    pub(super) fn run(self, settings: &Settings) -> Result<(), AppError> {
        let src = &self.name;
        let pattern = self.pattern.as_deref();
        let extension = self.extension.as_deref();
        let recursive = self.recursive;
        if let Some(dest) = self.new_name.as_deref() {
            if pattern.is_some() || extension.is_some() {
                let fm = FileManager::new(src, "", settings);
                fm.rename_matching_items(pattern, extension, recursive, &dest.to_string_lossy())?;
            } else {
                let fm = FileManager::new(src, dest, settings);
                fm.rename_path()?;
            }
        } else if pattern.is_some() || extension.is_some() {
            return Err(AppError::InvalidInput(
                "Bulk rename requires a rename template via the new_name argument".into(),
            ));
        } else {
            return Err(AppError::InvalidInput(
                "Provide a new name, or use --pattern/--extension with a rename template".into(),
            ));
        }

        Ok(())
    }
}
