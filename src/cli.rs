use crate::batch_module::BatchHandler;
use crate::error::AppError;
use crate::file_module::FileManager;
use crate::file_module::cleanup;
use crate::file_module::compress::{
    ArchiveFormat, CompressionMethod, CompressionPlan, CompressionPreset,
};
use crate::file_module::deploy::{self, BackupKind};
use crate::file_module::ignore::{IgnoreMatcher, IgnoreOptions};
use crate::file_module::organize;
use crate::file_module::remove;
use crate::remote;
use crate::settings::Settings;
use clap::{Args, Parser, Subcommand, ValueEnum, value_parser};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "arkive", about = "A simple file management tool")]
pub struct Cli {
    #[arg(long, help = "Disable trash, permanently delete files")]
    pub no_trash: bool,

    #[arg(short, long, help = "Enable verbose output")]
    pub verbose: bool,

    #[arg(long, help = "Preview operations without executing")]
    pub dry_run: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum TrashCommand {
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

#[derive(Args, Clone, Debug, Default)]
pub struct IgnoreArgs {
    /// Do not load the global Arkive ignore file
    #[arg(long)]
    no_global_ignore: bool,

    /// Do not load .arkiveignore from the source directory
    #[arg(long)]
    no_local_ignore: bool,

    /// Load an additional ignore file (may be repeated)
    #[arg(long = "ignore-file")]
    ignore_files: Vec<PathBuf>,

    /// Exclude a gitignore-style pattern (may be repeated)
    #[arg(long)]
    exclude: Vec<String>,

    /// Re-include a pattern with highest precedence (may be repeated)
    #[arg(long)]
    include: Vec<String>,

    /// Exclude files larger than a size such as 500MB or 2GB
    #[arg(long)]
    exclude_larger_than: Option<String>,
}

impl From<&IgnoreArgs> for IgnoreOptions {
    fn from(args: &IgnoreArgs) -> Self {
        Self {
            no_global: args.no_global_ignore,
            no_local: args.no_local_ignore,
            files: args.ignore_files.clone(),
            excludes: args.exclude.clone(),
            includes: args.include.clone(),
            exclude_larger_than: args.exclude_larger_than.clone(),
        }
    }
}

#[derive(Args)]
pub struct CompressArgs {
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
pub enum Command {
    /// Initialize the persistent metadata coordination lock
    MetadataInitLock,
    /// List or remove abandoned metadata temporary files
    MetadataCleanup,
    /// Rebuild the metadata index from intact shards
    MetadataRebuild,
    /// Sort files in one directory into extension-named folders
    Organize {
        #[command(subcommand)]
        command: OrganizeCommand,
    },
    /// View or update Arkive's persistent configuration
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },

    /// Manage a filesystem vault, including an OS-mounted SMB/NFS share
    Vault {
        #[command(subcommand)]
        command: VaultCommand,
    },

    /// Connect to a prototype Arkive server
    Remote {
        #[command(subcommand)]
        command: RemoteCommand,
    },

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

    /// Inspect ignore decisions
    Ignore {
        #[command(subcommand)]
        command: IgnoreCommand,
    },

    /// Rename a file or directory, or rename matching files/folders in a directory
    Rename {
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
    },

    /// Execute a batch of commands from a JSON file
    Batch {
        /// Path to batch file
        file: PathBuf,
        /// Print the preflight plan without running any jobs
        #[arg(long)]
        plan: bool,
    },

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

#[derive(Subcommand)]
pub enum OrganizeCommand {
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

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// Print the configuration file location without creating it
    Path,
    /// Print the complete configuration as JSON
    Show,
    /// Print one configuration value
    Get { key: ConfigKey },
    /// Set one configuration value
    Set { key: ConfigKey, value: String },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum ConfigKey {
    EnableTrash,
    Verbose,
    DryRun,
    Recursive,
    EnableMetadata,
    CompressionMethod,
    UseTimestamp,
}

#[derive(Subcommand)]
pub enum IgnoreCommand {
    /// Explain whether a path is included or excluded
    Check {
        /// File or directory to check
        path: PathBuf,

        /// Source root containing the local .arkiveignore
        #[arg(long, default_value = ".")]
        root: PathBuf,

        #[command(flatten)]
        ignore: IgnoreArgs,
    },
}

#[derive(Subcommand)]
pub enum VaultCommand {
    /// Initialize an existing empty directory as a versioned vault
    Init { path: PathBuf },
    /// Test read, write, rename, delete, and SHA-256 verification in an existing directory
    Check { path: PathBuf },
    /// Audit snapshot manifests and content-addressed objects
    Health {
        path: PathBuf,
        /// Print the health report as JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove verified objects that no snapshot references
    Gc {
        path: PathBuf,
        /// Print the garbage-collection report as JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove old snapshots while retaining a selected history
    Prune {
        path: PathBuf,
        /// Retain at least this many newest snapshots
        #[arg(long)]
        keep_last: usize,
        /// Also remove snapshots older than this many days, except the newest --keep-last
        #[arg(long)]
        older_than_days: Option<u64>,
        /// Retain a snapshot by its full ID; may be repeated
        #[arg(long = "protect")]
        protected: Vec<String>,
        /// Print the pruning report as JSON
        #[arg(long)]
        json: bool,
    },
    /// Configure and inspect the logical vault-storage quota
    Quota {
        #[command(subcommand)]
        command: QuotaCommand,
    },
    /// Snapshot a save file or directory into an initialized vault
    Snapshot {
        path: PathBuf,
        /// Current save file or directory to snapshot
        #[arg(required_unless_present = "profile", conflicts_with = "profile")]
        source: Option<PathBuf>,
        /// Optional description (up to 256 UTF-8 bytes)
        #[arg(long)]
        label: Option<String>,
        /// Name of a configured game profile to snapshot
        #[arg(long, required_unless_present = "source", conflicts_with = "source")]
        profile: Option<String>,
        /// Acknowledge a configured storage-quota warning for this snapshot
        #[arg(long)]
        yes: bool,
    },
    /// List snapshot history (manifest integrity is checked; objects are not read)
    Snapshots {
        path: PathBuf,
        /// Print complete snapshot manifests as JSON
        #[arg(long)]
        json: bool,
    },
    /// Verify a snapshot manifest and every referenced save object
    VerifySnapshot { path: PathBuf, snapshot: String },
    /// Compare a save source with a selected snapshot
    Diff {
        path: PathBuf,
        /// Full 64-character snapshot ID
        snapshot: String,
        /// Current save file or directory to compare
        #[arg(required_unless_present = "profile", conflicts_with = "profile")]
        source: Option<PathBuf>,
        /// Print the comparison as JSON
        #[arg(long)]
        json: bool,
        /// Name of a configured game profile to compare
        #[arg(long, required_unless_present = "source", conflicts_with = "source")]
        profile: Option<String>,
    },
    /// Compare a save source with the newest snapshot
    Status {
        path: PathBuf,
        /// Current save file or directory to compare
        #[arg(required_unless_present = "profile", conflicts_with = "profile")]
        source: Option<PathBuf>,
        /// Print the comparison as JSON
        #[arg(long)]
        json: bool,
        /// Name of a configured game profile to compare
        #[arg(long, required_unless_present = "source", conflicts_with = "source")]
        profile: Option<String>,
    },
    /// Restore a snapshot into a new, explicit destination directory
    Restore {
        path: PathBuf,
        /// Full 64-character snapshot ID
        snapshot: String,
        /// New directory that will receive the restored save; it must not already exist
        destination: PathBuf,
    },
    /// Manage named game-save profiles
    Profile {
        #[command(subcommand)]
        command: ProfileCommand,
    },
}

#[derive(Subcommand)]
pub enum RemoteCommand {
    /// Serve a vault and a bounded ordinary-files area over TLS
    Serve {
        vault: PathBuf,
        #[arg(long)]
        listen: SocketAddr,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        token_file: PathBuf,
        /// Use an existing server-owned directory instead of <VAULT>/remote-files
        #[arg(long)]
        files_root: Option<PathBuf>,
    },
    /// Check a server connection
    Check {
        #[arg(long)]
        address: SocketAddr,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        token_file: PathBuf,
    },
    /// Push an immutable vault snapshot
    Push {
        vault: PathBuf,
        snapshot: String,
        #[arg(long)]
        address: SocketAddr,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        token_file: PathBuf,
    },
    /// List entries inside the server's ordinary-files area
    List {
        #[arg(default_value = "")]
        path: String,
        #[arg(long)]
        address: SocketAddr,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        token_file: PathBuf,
    },
    /// Copy a local file or directory into the server's ordinary-files area
    Copy {
        source: PathBuf,
        destination: String,
        #[arg(long)]
        address: SocketAddr,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        token_file: PathBuf,
    },
    /// Download a file or directory from the server's ordinary-files area
    Download {
        source: String,
        destination: PathBuf,
        #[arg(long)]
        address: SocketAddr,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        token_file: PathBuf,
    },
}

#[derive(Subcommand)]
pub enum ProfileCommand {
    /// Add a named profile for a save file or directory
    Add {
        path: PathBuf,
        /// Profile name used by --profile
        name: String,
        /// Current save file or directory
        source: PathBuf,
    },
    /// List configured game-save profiles
    List {
        path: PathBuf,
        /// Print profiles as JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove a profile without deleting snapshots or save data
    Remove { path: PathBuf, name: String },
}

#[derive(Subcommand)]
pub enum QuotaCommand {
    /// Set the maximum logical storage used by snapshots and their objects
    Set {
        path: PathBuf,
        /// Maximum logical vault storage, for example 50GiB
        #[arg(long)]
        max_size: String,
        /// Require --yes once this percentage of the maximum would be used (1-99)
        #[arg(long, default_value_t = 80)]
        warn_at: u8,
    },
    /// Show configured quota and current logical vault usage
    Show {
        path: PathBuf,
        /// Print the quota report as JSON
        #[arg(long)]
        json: bool,
    },
}

fn handle_move(
    src: &Path,
    dest: &Path,
    recursive: bool,
    metadata: bool,
    ignore_args: &IgnoreArgs,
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
    ignore_args: &IgnoreArgs,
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

fn handle_compress(args: &CompressArgs, settings: &Settings) -> Result<(), AppError> {
    let src = &args.src;
    let dest = &args.dest;
    let plan =
        CompressionPlan::resolve(dest, args.format, args.method, settings.compression_method)?
            .with_tuning(args.level, args.selected_preset())?;
    let original = std::fs::canonicalize(src)?;
    let matcher = IgnoreMatcher::build(src, &IgnoreOptions::from(&args.ignore))?;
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

fn print_ignore_summary(stats: &crate::file_module::ignore::IgnoreStats, settings: &Settings) {
    if settings.verbose && stats.entries > 0 {
        println!(
            "Excluded {} item(s) totaling {} bytes",
            stats.entries, stats.bytes
        );
    }
}

fn handle_ignore(command: IgnoreCommand) -> Result<(), AppError> {
    match command {
        IgnoreCommand::Check { path, root, ignore } => {
            let matcher = IgnoreMatcher::build(&root, &IgnoreOptions::from(&ignore))?;
            let canonical_path = std::fs::canonicalize(&path)?;
            let metadata = std::fs::metadata(&canonical_path)?;
            let (excluded, reason) =
                matcher.decision(&canonical_path, metadata.is_dir(), metadata.len());
            println!(
                "{}: {:?}",
                if excluded { "EXCLUDED" } else { "INCLUDED" },
                path
            );
            println!("Matched rule: {}", reason.unwrap_or("none"));
            Ok(())
        }
    }
}

fn handle_rename(
    src: &Path,
    new_name: Option<&Path>,
    pattern: Option<&str>,
    extension: Option<&str>,
    recursive: bool,
    settings: &Settings,
) -> Result<(), AppError> {
    if let Some(dest) = new_name {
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

fn handle_batch(file: &Path, plan_only: bool, settings: &Settings) -> Result<(), AppError> {
    let file_str = file.to_str().ok_or_else(|| {
        AppError::InvalidInput(format!(
            "Batch file path contains invalid UTF‑8: {:?}",
            file
        ))
    })?;

    let batch_handler = BatchHandler::from_file(file_str, settings)?;
    if plan_only {
        batch_handler.plan()?.print();
    } else {
        batch_handler.run()?;
    }
    Ok(())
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

fn config_value(config: &crate::config_module::Config, key: ConfigKey) -> String {
    match key {
        ConfigKey::EnableTrash => config.enable_trash.to_string(),
        ConfigKey::Verbose => config.verbose.to_string(),
        ConfigKey::DryRun => config.dry_run.to_string(),
        ConfigKey::Recursive => config.recursive.to_string(),
        ConfigKey::EnableMetadata => config.enable_metadata.to_string(),
        ConfigKey::CompressionMethod => match config.compression_method {
            CompressionMethod::Gzip => "gzip".into(),
            CompressionMethod::Zstd => "zstd".into(),
            CompressionMethod::Lz4 => "lz4".into(),
            CompressionMethod::Xz => "xz".into(),
            CompressionMethod::Bzip2 => "bzip2".into(),
        },
        ConfigKey::UseTimestamp => config.use_timestamp.to_string(),
    }
}

fn set_config_value(
    config: &mut crate::config_module::Config,
    key: ConfigKey,
    value: &str,
) -> Result<(), AppError> {
    let bool_value = || {
        value.parse::<bool>().map_err(|_| {
            AppError::InvalidInput(format!(
                "{key:?} must be either true or false; received {value:?}"
            ))
        })
    };

    match key {
        ConfigKey::EnableTrash => config.enable_trash = bool_value()?,
        ConfigKey::Verbose => config.verbose = bool_value()?,
        ConfigKey::DryRun => config.dry_run = bool_value()?,
        ConfigKey::Recursive => config.recursive = bool_value()?,
        ConfigKey::EnableMetadata => config.enable_metadata = bool_value()?,
        ConfigKey::UseTimestamp => config.use_timestamp = bool_value()?,
        ConfigKey::CompressionMethod => {
            config.compression_method = value.parse().map_err(|_| {
                AppError::InvalidInput(format!(
                    "compression-method must be one of gzip, zstd, lz4, xz, or bzip2; received {value:?}"
                ))
            })?;
        }
    }
    Ok(())
}

fn handle_config(
    command: ConfigCommand,
    config_manager: &crate::config_module::ConfigManager,
    dry_run_requested: bool,
) -> Result<(), AppError> {
    match command {
        ConfigCommand::Path => println!("{}", config_manager.path().display()),
        ConfigCommand::Show => {
            let config = config_manager.load()?;
            let rendered = serde_json::to_string_pretty(&config).map_err(|error| {
                AppError::InvalidInput(format!("could not render configuration as JSON: {error}"))
            })?;
            println!("{rendered}")
        }
        ConfigCommand::Get { key } => println!("{}", config_value(&config_manager.load()?, key)),
        ConfigCommand::Set { key, value } => {
            let mut config = config_manager.load()?;
            set_config_value(&mut config, key, &value)?;
            if dry_run_requested {
                println!(
                    "[DRY-RUN] Would update {}: {}",
                    key.to_possible_value().unwrap().get_name(),
                    config_value(&config, key)
                );
                return Ok(());
            }
            config_manager.save(&config)?;
            println!(
                "Updated {}: {}",
                key.to_possible_value().unwrap().get_name(),
                config_value(&config, key)
            );
        }
    }
    Ok(())
}

pub fn cli_handler(
    cmd: Command,
    settings: &Settings,
    config_manager: &crate::config_module::ConfigManager,
    dry_run_requested: bool,
) -> Result<(), AppError> {
    match cmd {
        Command::MetadataCleanup => {
            let paths = crate::metadata_module::MetadataManager::new()
                .and_then(|manager| manager.cleanup_temporary_files(settings.dry_run))
                .map_err(|error| AppError::InvalidInput(error.to_string()))?;
            for path in &paths {
                println!(
                    "{} {}",
                    if settings.dry_run {
                        "[DRY-RUN] Would remove"
                    } else {
                        "Removed"
                    },
                    path.display()
                );
            }
            println!("{} temporary metadata file(s)", paths.len());
            Ok(())
        }
        Command::MetadataInitLock => {
            if settings.dry_run {
                println!("[DRY-RUN] Would initialize the metadata coordination lock");
            } else {
                crate::metadata_module::MetadataManager::new()
                    .and_then(|manager| manager.init_lock())
                    .map_err(|error| AppError::InvalidInput(error.to_string()))?;
                println!("Initialized metadata coordination lock");
            }
            Ok(())
        }
        Command::MetadataRebuild => {
            let manager = crate::metadata_module::MetadataManager::new()
                .map_err(|error| AppError::InvalidInput(error.to_string()))?;
            let count = manager
                .rebuild_index(settings.dry_run)
                .map_err(|error| AppError::InvalidInput(error.to_string()))?;
            if settings.dry_run {
                println!("[DRY-RUN] Would rebuild metadata index with {count} entries");
            } else {
                println!("Rebuilt metadata index with {count} entries");
            }
            Ok(())
        }
        Command::Organize { command } => match command {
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
        },
        Command::Config { command } => handle_config(command, config_manager, dry_run_requested),
        Command::Vault { command } => match command {
            VaultCommand::Init { path } => crate::vault::init(&path, settings.dry_run),
            VaultCommand::Check { path } => crate::vault::check(&path, settings.dry_run),
            VaultCommand::Health { path, json } => crate::vault::snapshots::health(&path, json),
            VaultCommand::Gc { path, json } => {
                crate::vault::snapshots::gc(&path, settings.dry_run, json)
            }
            VaultCommand::Prune {
                path,
                keep_last,
                older_than_days,
                protected,
                json,
            } => crate::vault::snapshots::prune(
                &path,
                keep_last,
                older_than_days,
                &protected,
                settings.dry_run,
                json,
            ),
            VaultCommand::Quota { command } => match command {
                QuotaCommand::Set {
                    path,
                    max_size,
                    warn_at,
                } => {
                    crate::vault::snapshots::quota_set(&path, &max_size, warn_at, settings.dry_run)
                }
                QuotaCommand::Show { path, json } => {
                    crate::vault::snapshots::quota_show(&path, json)
                }
            },
            VaultCommand::Snapshot {
                path,
                source,
                label,
                profile,
                yes,
            } => crate::vault::snapshots::create_selected(
                &path,
                source.as_deref(),
                profile.as_deref(),
                label,
                settings.dry_run,
                yes,
            ),
            VaultCommand::Snapshots { path, json } => crate::vault::snapshots::list(&path, json),
            VaultCommand::VerifySnapshot { path, snapshot } => {
                crate::vault::snapshots::verify(&path, &snapshot)
            }
            VaultCommand::Diff {
                path,
                snapshot,
                source,
                json,
                profile,
            } => crate::vault::snapshots::diff_selected(
                &path,
                &snapshot,
                source.as_deref(),
                profile.as_deref(),
                json,
            ),
            VaultCommand::Status {
                path,
                source,
                json,
                profile,
            } => crate::vault::snapshots::status_selected(
                &path,
                source.as_deref(),
                profile.as_deref(),
                json,
            ),
            VaultCommand::Restore {
                path,
                snapshot,
                destination,
            } => crate::vault::snapshots::restore(&path, &snapshot, &destination, settings.dry_run),
            VaultCommand::Profile { command } => match command {
                ProfileCommand::Add { path, name, source } => {
                    crate::vault::profiles::add(&path, &name, &source, settings.dry_run)
                }
                ProfileCommand::List { path, json } => crate::vault::profiles::list(&path, json),
                ProfileCommand::Remove { path, name } => {
                    crate::vault::profiles::remove(&path, &name, settings.dry_run)
                }
            },
        },
        Command::Remote { command } => match command {
            RemoteCommand::Serve {
                vault,
                listen,
                cert,
                key,
                token_file,
                files_root,
            } => {
                if settings.dry_run {
                    println!("[DRY-RUN] Would serve vault {vault:?} at {listen}");
                    Ok(())
                } else {
                    remote::serve(
                        &vault,
                        listen,
                        &cert,
                        &key,
                        &token_file,
                        files_root.as_deref(),
                    )
                }
            }
            RemoteCommand::Check {
                address,
                cert,
                token_file,
            } => remote::check(address, &cert, &token_file),
            RemoteCommand::Push {
                vault,
                snapshot,
                address,
                cert,
                token_file,
            } => remote::push(
                &vault,
                &snapshot,
                address,
                &cert,
                &token_file,
                settings.dry_run,
            ),
            RemoteCommand::List {
                path,
                address,
                cert,
                token_file,
            } => remote::list(address, &cert, &token_file, &path),
            RemoteCommand::Copy {
                source,
                destination,
                address,
                cert,
                token_file,
            } => remote::copy(
                &source,
                &destination,
                address,
                &cert,
                &token_file,
                settings.dry_run,
            ),
            RemoteCommand::Download {
                source,
                destination,
                address,
                cert,
                token_file,
            } => remote::download(
                &source,
                &destination,
                address,
                &cert,
                &token_file,
                settings.dry_run,
            ),
        },
        Command::Move {
            src,
            dest,
            recursive,
            metadata,
            ignore,
        } => handle_move(&src, &dest, recursive, metadata, &ignore, settings),
        Command::Copy {
            src,
            dest,
            recursive,
            metadata,
            ignore,
        } => handle_copy(&src, &dest, recursive, metadata, &ignore, settings),
        Command::Compress(args) => handle_compress(&args, settings),
        Command::Encrypt { src, dest } => crate::encryption::encrypt(&src, &dest, settings.dry_run),
        Command::Decrypt { src, dest } => crate::encryption::decrypt(&src, &dest, settings.dry_run),
        Command::Extract {
            archive,
            destination,
        } => {
            deploy::extract(&archive, &destination, settings)?;
            Ok(())
        }
        Command::Deploy {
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
        Command::Ignore { command } => handle_ignore(command),
        Command::Rename {
            name,
            new_name,
            pattern,
            extension,
            recursive,
        } => handle_rename(
            &name,
            new_name.as_deref(),
            pattern.as_deref(),
            extension.as_deref(),
            recursive,
            settings,
        ),
        Command::Batch { file, plan } => handle_batch(&file, plan, settings),
        Command::Trash { command } => match command {
            TrashCommand::List => handle_list_trash(settings),
            TrashCommand::Empty => handle_empty_trash(settings),
            TrashCommand::Restore { id, destination } => {
                FileManager::restore_trash(&id, destination.as_deref(), settings)?;
                Ok(())
            }
        },
        Command::EmptyTrash => handle_empty_trash(settings),
        Command::ListTrash => handle_list_trash(settings),
        Command::Deduplicate { path, trash } => handle_deduplicate(&path, trash, settings),
        Command::Cleanup {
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
        Command::Remove {
            path,
            pattern,
            extension,
            trash,
        } => handle_remove(&path, &pattern, extension.as_deref(), trash, settings),
    }
}

#[cfg(test)]
mod compression_tests {
    use super::*;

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
                let Command::Compress(args) = cli.command else {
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

#[cfg(test)]
mod config_tests {
    use super::*;

    #[test]
    fn config_setter_accepts_documented_values_and_reports_them_canonically() {
        let mut config = crate::config_module::Config::default();

        set_config_value(&mut config, ConfigKey::EnableTrash, "false").unwrap();
        set_config_value(&mut config, ConfigKey::CompressionMethod, "zst").unwrap();

        assert_eq!(config_value(&config, ConfigKey::EnableTrash), "false");
        assert_eq!(config_value(&config, ConfigKey::CompressionMethod), "zstd");
    }

    #[test]
    fn config_setter_rejects_invalid_values() {
        let mut config = crate::config_module::Config::default();

        assert!(set_config_value(&mut config, ConfigKey::Verbose, "yes").is_err());
        assert!(set_config_value(&mut config, ConfigKey::CompressionMethod, "brotli").is_err());
    }

    #[test]
    fn dry_run_config_set_does_not_create_a_configuration_file() {
        let temp = crate::test::TestDir::new("config-dry-run");
        let manager =
            crate::config_module::ConfigManager::from_path(temp.path().join("config.json"));

        handle_config(
            ConfigCommand::Set {
                key: ConfigKey::EnableTrash,
                value: "false".into(),
            },
            &manager,
            true,
        )
        .unwrap();

        assert!(!manager.path().exists());
    }

    #[test]
    fn config_set_writes_a_validated_value() {
        let temp = crate::test::TestDir::new("config-set");
        let manager =
            crate::config_module::ConfigManager::from_path(temp.path().join("config.json"));

        handle_config(
            ConfigCommand::Set {
                key: ConfigKey::CompressionMethod,
                value: "zstd".into(),
            },
            &manager,
            false,
        )
        .unwrap();

        assert_eq!(
            manager.load().unwrap().compression_method,
            CompressionMethod::Zstd
        );
    }
}
