use crate::error::AppError;
use crate::file_module::ignore::{IgnoreMatcher, IgnoreOptions};
use crate::settings::Settings;
use clap::{Args, Subcommand};
use std::path::PathBuf;

#[derive(Args)]
pub(super) struct IgnoreArgs {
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

impl From<IgnoreArgs> for IgnoreOptions {
    fn from(args: IgnoreArgs) -> Self {
        Self {
            no_global: args.no_global_ignore,
            no_local: args.no_local_ignore,
            files: args.ignore_files,
            excludes: args.exclude,
            includes: args.include,
            exclude_larger_than: args.exclude_larger_than,
        }
    }
}

#[derive(Subcommand)]
#[command(defer = true)]
pub(super) enum IgnoreCommand {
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

pub(super) fn print_ignore_summary(
    stats: &crate::file_module::ignore::IgnoreStats,
    settings: &Settings,
) {
    if settings.verbose && stats.entries > 0 {
        println!(
            "Excluded {} item(s) totaling {} bytes",
            stats.entries, stats.bytes
        );
    }
}

pub(super) fn handle_ignore(command: IgnoreCommand) -> Result<(), AppError> {
    match command {
        IgnoreCommand::Check { path, root, ignore } => {
            let matcher = IgnoreMatcher::build(&root, &IgnoreOptions::from(ignore))?;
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
