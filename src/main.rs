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

use crate::cli::Cli;
use crate::config_module::ConfigManager;
use crate::error::AppError;
use clap::Parser;

fn main() -> Result<(), AppError> {
    Cli::parse().run(&ConfigManager::new()?)
}
