use crate::error::AppError;
use crate::file_module::compress::CompressionMethod;
use clap::{Subcommand, ValueEnum};

#[derive(Subcommand)]
#[command(defer = true)]
pub(super) enum ConfigCommand {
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
pub(super) enum ConfigKey {
    EnableTrash,
    Verbose,
    DryRun,
    Recursive,
    EnableMetadata,
    CompressionMethod,
    UseTimestamp,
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

pub(super) fn handle_config(
    command: ConfigCommand,
    config_manager: &crate::config_module::ConfigManager,
    mut config: crate::config_module::Config,
    dry_run_requested: bool,
) -> Result<(), AppError> {
    match command {
        ConfigCommand::Path => println!("{}", config_manager.path().display()),
        ConfigCommand::Show => {
            let rendered = serde_json::to_string_pretty(&config).map_err(|error| {
                AppError::InvalidInput(format!("could not render configuration as JSON: {error}"))
            })?;
            println!("{rendered}")
        }
        ConfigCommand::Get { key } => println!("{}", config_value(&config, key)),
        ConfigCommand::Set { key, value } => {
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
            manager.load().unwrap(),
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
            manager.load().unwrap(),
            false,
        )
        .unwrap();

        assert_eq!(
            manager.load().unwrap().compression_method,
            CompressionMethod::Zstd
        );
    }
}
