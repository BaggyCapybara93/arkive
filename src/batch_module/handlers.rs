use crate::settings::Settings;
use serde_json;
use std::fs;
use std::sync::Arc;

use crate::batch_module::file::BatchFile;
use crate::batch_module::job::BatchCompressionMethod;
use crate::batch_module::plan::BatchPlan;
use crate::batch_module::thread_pool::ThreadPool;
use crate::batch_module::{BatchError, Job};

use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

impl From<BatchCompressionMethod> for crate::file_module::compress::CompressionMethod {
    fn from(batch_method: BatchCompressionMethod) -> Self {
        match batch_method {
            BatchCompressionMethod::Gzip => crate::file_module::compress::CompressionMethod::Gzip,
            BatchCompressionMethod::Zstd => crate::file_module::compress::CompressionMethod::Zstd,
            BatchCompressionMethod::Lz4 => crate::file_module::compress::CompressionMethod::Lz4,
            BatchCompressionMethod::Xz => crate::file_module::compress::CompressionMethod::Xz,
            BatchCompressionMethod::Bzip2 => crate::file_module::compress::CompressionMethod::Bzip2,
        }
    }
}

pub struct BatchHandler {
    pub commands: Vec<Job>,
}

impl BatchHandler {
    pub fn new(commands: Vec<Job>, settings: &Settings) -> Self {
        let settings = Arc::new(*settings);
        let commands = commands
            .into_iter()
            .map(|mut job| {
                job.settings = Some(settings.clone());
                job
            })
            .collect();
        BatchHandler { commands }
    }

    pub fn from_file(path: &str, settings: &Settings) -> Result<Self, BatchError> {
        let batch_content = fs::read_to_string(path)?;
        // Try parsing as BatchFile first (new format with "operations" key)
        if let Ok(batch) = serde_json::from_str::<BatchFile>(&batch_content) {
            return Ok(BatchHandler::new(batch.operations, settings));
        }
        // Fall back to plain Vec<Job> (old format)
        let commands: Vec<Job> = serde_json::from_str(&batch_content)?;
        Ok(BatchHandler::new(commands, settings))
    }

    pub fn run(&self) -> Result<(), BatchError> {
        let plan = self.plan()?;
        plan.print();

        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);

        let multi = MultiProgress::new();

        let progress = if !self.commands.is_empty() {
            let bar = multi.add(ProgressBar::new(self.commands.len() as u64));
            bar.set_message("Running batch jobs");
            bar.set_style(
                ProgressStyle::with_template("{msg} [{bar:40.cyan/blue}] {pos}/{len}")
                    .unwrap()
                    .progress_chars("=>-"),
            );
            Some(bar)
        } else {
            None
        };

        // Use half of the available threads to prevent overwhelming the system
        let max_threads = std::cmp::max(1, threads / 2);

        // Prevent adding more threads than jobs in batch file
        let job_count = self.commands.len();
        let worker_count = std::cmp::min(max_threads, job_count.max(1));

        // Hand a clone of the bar to the pool; each worker thread will clone it
        // again internally so it can call .inc(1) when its own job finishes.
        let pool = ThreadPool::new(worker_count, progress.clone(), multi);

        // Reserve one CPU for each batch job before assigning codec workers.
        let zstd_workers =
            crate::file_module::compress::zstd_workers_for_budget(threads, worker_count);
        let mut submission_error = None;
        for (index, job) in self.commands.iter().enumerate() {
            let mut job = job.clone();
            if let Some(settings) = &mut job.settings {
                Arc::make_mut(settings).zstd_workers = Some(zstd_workers);
            }
            if let Err(error) = pool.add_job(index + 1, job) {
                submission_error = Some(error);
                break;
            }
        }

        // Wait for all jobs to complete
        let result = match (submission_error, pool.join()) {
            (_, Err(error)) => Err(error),
            (Some(error), Ok(())) => Err(error),
            (None, Ok(())) => Ok(()),
        };

        if let Some(bar) = progress {
            if result.is_ok() {
                bar.finish_with_message("Batch complete");
            } else {
                bar.abandon_with_message("Batch failed");
            }
        }

        result
    }

    pub fn plan(&self) -> Result<BatchPlan, BatchError> {
        BatchPlan::build(&self.commands)
    }
}

#[cfg(test)]
mod tests {
    use super::BatchHandler;
    use crate::batch_module::job::{
        BatchArchiveFormat, BatchCleanup, BatchCompressionMethod, WorkType,
    };
    use crate::batch_module::{BatchError, Job};
    use crate::file_module::FileManagerError;
    use crate::settings::Settings;
    use crate::test::TestDir;
    use std::error::Error;
    use std::path::Path;

    fn copy_job(source: &Path, destination: &Path) -> Job {
        Job {
            work_type: WorkType::Copy,
            source: source.to_string_lossy().into_owned(),
            destination: Some(destination.to_string_lossy().into_owned()),
            recursive: None,
            cleanup: None,
            compression_method: None,
            archive_format: None,
            timestamp: None,
            settings: None,
        }
    }

    #[test]
    fn batch_zstd_archives_round_trip() {
        use std::io::Read;
        let temp = TestDir::new("batch-zstd-roundtrip");
        let data: Vec<u8> = (0..3_000_000)
            .map(|i| ((i * 17 + i / 197) % 256) as u8)
            .collect();
        let mut jobs = Vec::new();
        for index in 0..2 {
            let source = temp.path().join(format!("source-{index}"));
            let destination = temp.path().join(format!("archive-{index}.tar.zst"));
            std::fs::write(&source, &data).unwrap();
            let mut job = copy_job(&source, &destination);
            job.work_type = WorkType::Compress;
            job.compression_method = Some(BatchCompressionMethod::Zstd);
            jobs.push(job);
        }
        BatchHandler::new(jobs, &Settings::default()).run().unwrap();
        for index in 0..2 {
            let file =
                std::fs::File::open(temp.path().join(format!("archive-{index}.tar.zst"))).unwrap();
            let decoder = zstd::Decoder::new(file).unwrap();
            let mut archive = tar::Archive::new(decoder);
            let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
            assert_eq!(
                entry.path().unwrap(),
                std::path::PathBuf::from(format!("source-{index}"))
            );
            let mut restored = Vec::new();
            entry.read_to_end(&mut restored).unwrap();
            assert_eq!(restored, data);
        }
    }

    #[test]
    fn validation_error_identifies_job_and_preserves_cause() {
        let temp = TestDir::new("batch-validation-error");
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("destination.txt");
        let first = copy_job(&source, &destination);
        let mut second = copy_job(&source, &destination);
        second.cleanup = Some(BatchCleanup::default());
        let handler = BatchHandler::new(vec![first, second], &Settings::default());

        let error = handler.run().unwrap_err();

        assert!(matches!(&error, BatchError::Job { index: 2, .. }));
        assert!(
            Error::source(&error)
                .unwrap()
                .downcast_ref::<FileManagerError>()
                .is_some()
        );
        assert!(!destination.exists());
    }

    #[test]
    fn plan_rejects_invalid_later_job_before_any_copy() {
        let temp = TestDir::new("batch-plan-validation");
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("destination.txt");
        std::fs::write(&source, b"source").unwrap();
        let first = copy_job(&source, &destination);
        let mut second = copy_job(&source, &temp.path().join("archive.zip"));
        second.work_type = WorkType::Compress;
        second.archive_format = Some(BatchArchiveFormat::Zip);
        second.compression_method = Some(BatchCompressionMethod::Gzip);
        let handler = BatchHandler::new(vec![first, second], &Settings::default());

        let error = handler.run().unwrap_err();

        assert!(matches!(error, BatchError::Job { index: 2, .. }));
        assert!(!destination.exists());
    }

    #[test]
    fn execution_error_identifies_job_and_preserves_cause() {
        let temp = TestDir::new("batch-execution-error");
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("destination.txt");
        let missing = temp.path().join("missing.txt");
        let other_destination = temp.path().join("other.txt");
        std::fs::write(&source, b"copied").unwrap();
        let handler = BatchHandler::new(
            vec![
                copy_job(&source, &destination),
                copy_job(&missing, &other_destination),
            ],
            &Settings::default(),
        );

        let error = handler.run().unwrap_err();

        assert!(matches!(&error, BatchError::Job { index: 2, .. }));
        assert!(
            Error::source(&error)
                .unwrap()
                .downcast_ref::<FileManagerError>()
                .is_some()
        );
        assert_eq!(std::fs::read(destination).unwrap(), b"copied");
    }

    #[test]
    fn multiple_failures_report_the_lowest_numbered_job() {
        let temp = TestDir::new("batch-multiple-errors");
        let handler = BatchHandler::new(
            vec![
                copy_job(&temp.path().join("missing-1"), &temp.path().join("copy-1")),
                copy_job(&temp.path().join("missing-2"), &temp.path().join("copy-2")),
            ],
            &Settings::default(),
        );

        let error = handler.run().unwrap_err();

        assert!(matches!(error, BatchError::Job { index: 1, .. }));
    }
}
