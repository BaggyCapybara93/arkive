use crate::error::AppError;
use crate::file_module::{FileManager, cleanup, remove};
use crate::settings::Settings;
use clap::Subcommand;
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
#[command(defer = true)]
pub(super) enum TrashCommand {
    /// List trashed items and their IDs
    List,
    /// Permanently empty the trash
    Empty,
    /// Restore an item to its original path or an explicit destination
    Restore {
        id: String,
        /// Full path to restore the item to
        #[arg(long, short)]
        destination: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
#[command(defer = true)]
pub(super) enum MaintenanceCommand {
    /// Manage trashed items
    Trash {
        #[command(subcommand)]
        command: TrashCommand,
    },

    /// Empty the arkive trash directory
    EmptyTrash,

    /// List contents of the arkive trash directory
    ListTrash,

    /// Scan a directory for files with the same hash
    Deduplicate {
        /// Path of folder
        path: PathBuf,

        #[arg(long, help = "Keep deleted files in arkive trash")]
        trash: bool,
    },

    /// Clean up the workspace with multiple options
    Cleanup {
        /// Path to scan (default: current directory)
        path: Option<PathBuf>,

        #[arg(long, help = "Empty the arkive trash directory")]
        empty_trash: bool,

        #[arg(long, help = "Scan for and remove duplicate files")]
        deduplicate: bool,

        #[arg(long, help = "Scan for unused files (not accessed in 30+ days)")]
        scan_unused: bool,

        #[arg(long, help = "Scan for and remove empty directories")]
        scan_empty_dirs: bool,
    },

    /// Remove files based on name pattern or extension
    Remove {
        /// Path to scan (default: current directory)
        path: PathBuf,

        /// Pattern to match file names (supports glob patterns like *.log, *.txt, or specific names)
        #[arg(short, long)]
        pattern: String,

        /// Extension to match (e.g., .log, .txt)
        #[arg(short, long, conflicts_with = "pattern")]
        extension: Option<String>,

        /// Keep files in arkive trash instead of permanently deleting
        #[arg(long, help = "Move files to arkive trash")]
        trash: bool,
    },
}

impl MaintenanceCommand {
    pub(super) fn run(self, settings: &Settings) -> Result<(), AppError> {
        match self {
            MaintenanceCommand::Trash { command } => match command {
                TrashCommand::List => handle_list_trash(settings),
                TrashCommand::Empty => handle_empty_trash(settings),
                TrashCommand::Restore { id, destination } => {
                    FileManager::restore_trash(&id, destination.as_deref(), settings)?;
                    Ok(())
                }
            },
            MaintenanceCommand::EmptyTrash => handle_empty_trash(settings),
            MaintenanceCommand::ListTrash => handle_list_trash(settings),
            MaintenanceCommand::Deduplicate { path, trash } => {
                handle_deduplicate(&path, trash, settings)
            }
            MaintenanceCommand::Cleanup {
                path,
                empty_trash,
                deduplicate,
                scan_unused,
                scan_empty_dirs,
            } => {
                let options = cleanup::CleanupOptions {
                    empty_trash,
                    deduplicate,
                    scan_unused,
                    scan_empty_dirs,
                };
                handle_cleanup(path.as_deref(), options, settings)
            }
            MaintenanceCommand::Remove {
                path,
                pattern,
                extension,
                trash,
            } => handle_remove(&path, &pattern, extension.as_deref(), trash, settings),
        }
    }
}

fn handle_deduplicate(path: &Path, to_trash: bool, settings: &Settings) -> Result<(), AppError> {
    let fm = FileManager::new(path, "", settings);
    fm.folder_deduplication(to_trash)?;
    Ok(())
}

fn handle_cleanup(
    path: Option<&Path>,
    options: cleanup::CleanupOptions,
    settings: &Settings,
) -> Result<(), AppError> {
    let path = path.map_or(Path::new("."), |p| p);
    let fm = FileManager::new(path, "", settings);
    fm.cleanup(options)?;
    Ok(())
}

fn handle_remove(
    path: &Path,
    pattern: &str,
    extension: Option<&str>,
    trash: bool,
    settings: &Settings,
) -> Result<(), AppError> {
    let fm = FileManager::new(path, "", settings);
    let options = remove::RemoveOptions {
        trash,
        dry_run: settings.dry_run,
        verbose: settings.verbose,
    };
    fm.remove_files(pattern, extension, options)?;
    Ok(())
}

fn handle_empty_trash(settings: &Settings) -> Result<(), AppError> {
    FileManager::empty_trash(settings)?;
    Ok(())
}

fn handle_list_trash(settings: &Settings) -> Result<(), AppError> {
    FileManager::list_trash(settings)?;
    Ok(())
}
