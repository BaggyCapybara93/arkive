//! CLI entry point. Each command family owns its arguments and dispatch.
//! Flattened families keep their commands at the top level of the public CLI.
mod archives;
mod batch;
mod config;
mod files;
mod ignore;
mod maintenance;
mod metadata;
mod remote;
mod vault;

use archives::ArchiveCommand;
use batch::BatchArgs;
use config::ConfigCommand;
use files::{OrganizeCommand, RenameArgs, TransferCommand};
use ignore::IgnoreCommand;
use maintenance::MaintenanceCommand;
use metadata::MetadataCommand;
use remote::RemoteCommand;
use vault::VaultCommand;

use crate::config_module::ConfigManager;
use crate::error::AppError;
use crate::settings::Settings;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "arkive", about = "A simple file management tool")]
pub struct Cli {
    #[arg(long, help = "Disable trash, permanently delete files")]
    no_trash: bool,

    #[arg(short, long, help = "Enable verbose output")]
    verbose: bool,

    #[arg(long, help = "Preview operations without executing")]
    dry_run: bool,

    #[command(subcommand)]
    command: Command,
}

// Build only the selected command's argument definitions on the startup path.
#[derive(Subcommand)]
#[command(defer = true)]
enum Command {
    #[command(flatten)]
    Metadata(MetadataCommand),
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

    #[command(flatten)]
    Transfer(TransferCommand),
    #[command(flatten)]
    Archive(ArchiveCommand),
    /// Inspect ignore decisions
    Ignore {
        #[command(subcommand)]
        command: IgnoreCommand,
    },

    /// Rename a file or directory, or rename matching files/folders in a directory
    Rename(RenameArgs),

    /// Execute a batch of commands from a JSON file
    Batch(BatchArgs),

    #[command(flatten)]
    Maintenance(MaintenanceCommand),
}

impl Cli {
    pub fn run(self, manager: &ConfigManager) -> Result<(), AppError> {
        if !self.dry_run && self.command.creates_config() {
            manager.create_default_config()?;
        }
        let config = manager.load()?;
        let settings = &Settings {
            enable_trash: !self.no_trash && config.enable_trash,
            verbose: self.verbose || config.verbose,
            dry_run: self.dry_run || config.dry_run,
            recursive: config.recursive,
            enable_metadata: config.enable_metadata,
            compression_method: config.compression_method,
            use_timestamp: config.use_timestamp,
            zstd_workers: None,
        };
        match self.command {
            Command::Metadata(command) => command.run(settings),
            Command::Organize { command } => command.run(settings),
            // Only an explicit --dry-run should prevent "config set dry-run false".
            Command::Config { command } => {
                config::handle_config(command, manager, config, self.dry_run)
            }
            Command::Vault { command } => command.run(settings),
            Command::Remote { command } => command.run(settings),
            Command::Transfer(command) => command.run(settings),
            Command::Archive(command) => command.run(settings),
            Command::Ignore { command } => ignore::handle_ignore(command),
            Command::Rename(args) => args.run(settings),
            Command::Batch(args) => args.run(settings),
            Command::Maintenance(command) => command.run(settings),
        }
    }
}

impl Command {
    fn creates_config(&self) -> bool {
        !matches!(
            self,
            Self::Config { .. }
                | Self::Remote { .. }
                | Self::Batch(BatchArgs { plan: true, .. })
                | Self::Archive(ArchiveCommand::Encrypt { .. } | ArchiveCommand::Decrypt { .. })
        )
    }
}

#[cfg(test)]
mod tests;
