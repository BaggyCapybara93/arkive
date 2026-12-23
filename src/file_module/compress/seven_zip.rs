use std::fs::File;
use std::io::Write;
use std::path::Path;

use sevenz_rust2::{ArchiveEntry, ArchiveWriter, SourceReader, encoder_options::Lzma2Options};

use crate::file_module::FileManagerError;

// Group small files for solid compression, keeping open descriptors bounded per job.
const FILES_PER_BLOCK: usize = 16;
const BLOCK_BYTES: u64 = 64 * 1024 * 1024;

pub(super) struct Writer {
    archive: ArchiveWriter<File>,
    pending: Vec<(ArchiveEntry, SourceReader<File>)>,
    bytes: u64,
}

impl Writer {
    pub(super) fn new(file: File, level: u8) -> Result<Self, FileManagerError> {
        let mut archive = ArchiveWriter::new(file)?;
        archive.set_content_methods(vec![Lzma2Options::from_level(level.into()).into()]);
        Ok(Self {
            archive,
            pending: Vec::new(),
            bytes: 0,
        })
    }

    pub(super) fn append(
        &mut self,
        path: &Path,
        name: &str,
        directory: bool,
    ) -> Result<(), FileManagerError> {
        if name.contains(':') {
            return Err(FileManagerError::InvalidInput(format!(
                "Unsupported 7z path: {name:?}"
            )));
        }
        let mut entry = ArchiveEntry::from_path(path, name.into());
        if entry.is_directory() != directory || (!directory && !entry.has_stream()) {
            return Err(FileManagerError::InvalidInput(format!(
                "Source changed type: {path:?}"
            )));
        }
        // Some readers need explicit directory attributes to grant traversal.
        // Never export setuid, setgid or sticky bits.
        entry.windows_attributes &= !(0o7000 << 16);
        if directory {
            entry.has_windows_attributes = true;
            entry.windows_attributes |= 0x10;
            self.archive.push_archive_entry::<File>(entry, None)?;
            return Ok(());
        }
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        if size == 0 {
            self.archive.push_archive_entry::<File>(entry, None)?;
            return Ok(());
        }
        if self.bytes.saturating_add(size) > BLOCK_BYTES {
            self.flush_block()?;
        }
        self.pending.push((entry, SourceReader::new(file)));
        self.bytes += size;
        if self.pending.len() == FILES_PER_BLOCK || self.bytes >= BLOCK_BYTES {
            self.flush_block()?;
        }
        Ok(())
    }

    fn flush_block(&mut self) -> Result<(), FileManagerError> {
        if !self.pending.is_empty() {
            let (entries, readers) = self.pending.drain(..).unzip();
            self.archive.push_archive_entries(entries, readers)?;
            self.bytes = 0;
        }
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<(), FileManagerError> {
        self.flush_block()?;
        self.archive.finish()?.flush()?;
        Ok(())
    }
}
