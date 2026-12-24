use crate::error::AppError;
use crate::settings::Settings;
use clap::Subcommand;
use std::path::PathBuf;

#[derive(Subcommand)]
#[command(defer = true)]
pub(super) enum VaultCommand {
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
#[command(defer = true)]
pub(super) enum ProfileCommand {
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
#[command(defer = true)]
pub(super) enum QuotaCommand {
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

impl VaultCommand {
    pub(super) fn run(self, settings: &Settings) -> Result<(), AppError> {
        match self {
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
        }
    }
}
