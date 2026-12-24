use crate::error::AppError;
use crate::settings::Settings;
use clap::Subcommand;

#[derive(Subcommand)]
#[command(defer = true)]
pub(super) enum MetadataCommand {
    /// Initialize the persistent metadata coordination lock
    #[command(name = "metadata-init-lock")]
    InitLock,
    /// List or remove abandoned metadata temporary files
    #[command(name = "metadata-cleanup")]
    Cleanup,
    /// Rebuild the metadata index from intact shards
    #[command(name = "metadata-rebuild")]
    Rebuild,
}

impl MetadataCommand {
    pub(super) fn run(self, settings: &Settings) -> Result<(), AppError> {
        match self {
            MetadataCommand::Cleanup => {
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
            MetadataCommand::InitLock => {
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
            MetadataCommand::Rebuild => {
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
        }
    }
}
