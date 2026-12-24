use crate::batch_module::BatchHandler;
use crate::error::AppError;
use crate::settings::Settings;
use clap::Args;
use std::path::PathBuf;

#[derive(Args)]
pub(super) struct BatchArgs {
    /// Path to batch file
    file: PathBuf,
    /// Print the preflight plan without running any jobs
    #[arg(long)]
    pub(super) plan: bool,
}

impl BatchArgs {
    pub(super) fn run(self, settings: &Settings) -> Result<(), AppError> {
        let file = self.file.to_str().ok_or_else(|| {
            AppError::InvalidInput(format!(
                "Batch file path contains invalid UTF‑8: {:?}",
                self.file
            ))
        })?;
        let handler = BatchHandler::from_file(file, settings)?;
        if self.plan {
            handler.plan()?.print();
        } else {
            handler.run()?;
        }
        Ok(())
    }
}
