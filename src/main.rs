mod batch_module;
mod cli;
mod config_module;
mod encryption;
mod error;
mod file_module;
mod file_validation;
mod metadata_module;
mod remote;
mod settings;
#[cfg(test)]
mod test;
mod vault;

use crate::cli::cli_handler;
use crate::config_module::ConfigManager;
use crate::error::AppError;
use crate::settings::Settings;
use clap::Parser;

fn main() -> Result<(), AppError> {
    let cli = crate::cli::Cli::parse();
    let dry_run_requested = cli.dry_run;

    let config_manager = ConfigManager::new()?;
    let skip_config_creation = matches!(
        cli.command,
        crate::cli::Command::Config { .. }
            | crate::cli::Command::Encrypt { .. }
            | crate::cli::Command::Decrypt { .. }
            | crate::cli::Command::Batch { plan: true, .. }
            | crate::cli::Command::Remote { .. }
    );
    if !cli.dry_run && !skip_config_creation {
        config_manager.create_default_config()?;
    }

    let config = config_manager.load()?;

    let settings = Settings {
        enable_trash: if cli.no_trash {
            false
        } else {
            config.enable_trash
        },
        verbose: if cli.verbose { true } else { config.verbose },
        dry_run: if cli.dry_run { true } else { config.dry_run },
        recursive: config.recursive,
        enable_metadata: config.enable_metadata,
        compression_method: config.compression_method,
        use_timestamp: config.use_timestamp,
        zstd_workers: None,
    };

    cli_handler(cli.command, &settings, &config_manager, dry_run_requested)?;
    Ok(())
}
