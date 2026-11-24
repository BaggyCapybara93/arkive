use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::metadata_module::error::MetadataError;
use crate::metadata_module::local_manager::ShardData;

///This manages the core metadata folder
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalIndex {
    #[serde(default = "metadata_format_version")]
    pub version: u8,
    #[serde(default)]
    pub map: HashMap<PathBuf, PathBuf>,
}

fn metadata_format_version() -> u8 {
    1
}

impl Default for GlobalIndex {
    fn default() -> Self {
        Self {
            version: metadata_format_version(),
            map: HashMap::new(),
        }
    }
}
pub struct CoreMetadataManager {
    index_path: PathBuf,
    shards_dir: PathBuf,
}

impl CoreMetadataManager {
    fn pending_path(&self) -> PathBuf {
        self.index_path
            .parent()
            .expect("index has a parent")
            .join(".metadata.pending")
    }

    pub(crate) fn check_pending(&self) -> Result<(), MetadataError> {
        let path = self.pending_path();
        match fs::symlink_metadata(&path) {
            Ok(_) => Err(MetadataError::InterruptedUpdate { path }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(MetadataError::io(
                "inspect metadata transaction marker",
                path,
                e,
            )),
        }
    }

    pub(crate) fn begin_update(&self) -> Result<(), MetadataError> {
        let path = self.pending_path();
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| MetadataError::io("create metadata transaction marker", &path, e))?;
        file.sync_all()
            .map_err(|e| MetadataError::io("sync metadata transaction marker", path, e))
    }

    pub(crate) fn finish_update(&self) -> Result<(), MetadataError> {
        let path = self.pending_path();
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(MetadataError::io(
                "remove metadata transaction marker",
                path,
                e,
            )),
        }
    }

    /// Enumerate only the exact names emitted by the metadata writers. Entries
    /// that are not regular files, including symlinks, are never candidates.
    pub(crate) fn temporary_files(&self) -> Result<Vec<PathBuf>, MetadataError> {
        fn scan(dir: &Path, shards: bool, found: &mut Vec<PathBuf>) -> Result<(), MetadataError> {
            let metadata = match fs::symlink_metadata(dir) {
                Ok(metadata) => metadata,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => {
                    return Err(MetadataError::io(
                        "inspect metadata temporary directory",
                        dir,
                        e,
                    ));
                }
            };
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(MetadataError::InvalidInput(format!(
                    "Metadata temporary directory is not a real directory: {dir:?}"
                )));
            }
            let entries = match fs::read_dir(dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => {
                    return Err(MetadataError::io(
                        "read metadata temporary directory",
                        dir,
                        e,
                    ));
                }
            };
            for entry in entries {
                let entry = entry
                    .map_err(|e| MetadataError::io("read metadata temporary entry", dir, e))?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                let Some((prefix, timestamp)) = name.rsplit_once(".tmp.") else {
                    continue;
                };
                if timestamp.is_empty() || !timestamp.bytes().all(|b| b.is_ascii_digit()) {
                    continue;
                }
                let matches = if shards {
                    prefix
                        .strip_prefix(".dir_")
                        .and_then(|s| s.strip_suffix(".json"))
                        .is_some_and(|hash| {
                            hash.len() == 64
                                && hash
                                    .bytes()
                                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                        })
                } else {
                    prefix == ".index.json"
                };
                if matches
                    && entry
                        .file_type()
                        .map_err(|e| {
                            MetadataError::io("inspect temporary metadata file", entry.path(), e)
                        })?
                        .is_file()
                {
                    found.push(entry.path());
                }
            }
            Ok(())
        }
        let mut found = Vec::new();
        scan(
            self.index_path.parent().expect("index has a parent"),
            false,
            &mut found,
        )?;
        scan(&self.shards_dir, true, &mut found)?;
        found.sort();
        Ok(found)
    }

    /// Lock a persistent coordination file. Never unlink it: processes that
    /// already opened it would otherwise lock a different inode from newcomers.
    pub(crate) fn lock(&self, create: bool) -> Result<fs::File, MetadataError> {
        let core_dir = self.index_path.parent().expect("index has a parent");
        if create {
            fs::create_dir_all(core_dir)
                .map_err(|e| MetadataError::io("create metadata directory", core_dir, e))?;
        }
        let path = core_dir.join(".metadata.lock");
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(create);
        let file = options.open(&path).map_err(|e| {
            if !create && e.kind() == std::io::ErrorKind::NotFound {
                MetadataError::InvalidInput(format!(
                    "Metadata lock is not initialized at {path:?}; run `arkive metadata-init-lock` before a metadata dry run"
                ))
            } else {
                MetadataError::io("open metadata lock", &path, e)
            }
        })?;
        if !file
            .metadata()
            .map_err(|e| MetadataError::io("inspect metadata lock", &path, e))?
            .is_file()
        {
            return Err(MetadataError::InvalidInput(format!(
                "Metadata lock is not a regular file: {path:?}"
            )));
        }
        file.lock()
            .map_err(|e| MetadataError::io("acquire metadata lock", &path, e))?;
        Ok(file)
    }

    pub fn new() -> Result<Self, MetadataError> {
        let exe_dir = std::env::current_exe()
            .map_err(|e| MetadataError::PathError(format!("Failed to get executable path: {}", e)))?
            .parent()
            .ok_or_else(|| {
                MetadataError::PathError("Executable has no parent directory".to_string())
            })?
            .to_path_buf();

        Ok(Self::from_core_dir(exe_dir.join("core")))
    }

    pub(crate) fn from_core_dir(core_dir: PathBuf) -> Self {
        let index_path = core_dir.join("index.json");
        let shards_dir = core_dir.join("shards");

        Self {
            index_path,
            shards_dir,
        }
    }

    pub fn canonicalize(&self, path: &Path) -> Result<PathBuf, MetadataError> {
        fs::canonicalize(path)
            .map_err(|source| MetadataError::io("canonicalize metadata path", path, source))
    }

    //Index loading/saving
    pub fn load_index(&self) -> Result<GlobalIndex, MetadataError> {
        let content = match fs::read_to_string(&self.index_path) {
            Ok(content) => content,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                match fs::read_dir(&self.shards_dir) {
                    Ok(mut entries) => {
                        // Any entry warrants recovery, including corrupt or unexpected
                        // files: treating them as an empty store could hide data.
                        if let Some(entry) = entries.next() {
                            entry.map_err(|source| {
                                MetadataError::io(
                                    "read metadata shard entry",
                                    &self.shards_dir,
                                    source,
                                )
                            })?;
                            return Err(MetadataError::MissingIndex {
                                path: self.index_path.clone(),
                            });
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(source) => {
                        return Err(MetadataError::io(
                            "read metadata shards directory",
                            &self.shards_dir,
                            source,
                        ));
                    }
                }
                return Ok(GlobalIndex::default());
            }
            Err(source) => {
                return Err(MetadataError::io(
                    "read metadata index",
                    &self.index_path,
                    source,
                ));
            }
        };
        let index =
            serde_json::from_str(&content).map_err(|source| MetadataError::CorruptIndex {
                path: self.index_path.clone(),
                source,
            })?;
        Ok(index)
    }

    pub fn save_index(&self, index: &GlobalIndex) -> Result<(), MetadataError> {
        if let Some(parent) = self.index_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|source| MetadataError::io("create metadata directory", parent, source))?;
        }
        let content = serde_json::to_vec(index).map_err(|source| {
            MetadataError::json("serialize metadata index", &self.index_path, source)
        })?;
        Self::atomic_write_file(&self.index_path, &content)?;
        Ok(())
    }

    fn atomic_write_file(path: &Path, contents: &[u8]) -> Result<(), MetadataError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|source| MetadataError::io("create metadata directory", parent, source))?;
        }

        let temp_path = Self::temp_path(path)?;
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|source| {
                MetadataError::io("create temporary metadata file", &temp_path, source)
            })?;

        if let Err(source) = output.write_all(contents) {
            return Err(Self::cleanup_after_failure(
                "write temporary metadata file",
                path,
                &temp_path,
                MetadataError::io("write temporary metadata file", &temp_path, source),
            ));
        }
        if let Err(source) = output.flush() {
            return Err(Self::cleanup_after_failure(
                "flush temporary metadata file",
                path,
                &temp_path,
                MetadataError::io("flush temporary metadata file", &temp_path, source),
            ));
        }
        if let Err(source) = output.sync_all() {
            return Err(Self::cleanup_after_failure(
                "sync temporary metadata file",
                path,
                &temp_path,
                MetadataError::io("sync temporary metadata file", &temp_path, source),
            ));
        }
        drop(output);

        match fs::rename(&temp_path, path) {
            Ok(()) => Ok(()),
            Err(source) => Err(Self::cleanup_after_failure(
                "publish metadata file",
                path,
                &temp_path,
                MetadataError::io("publish metadata file", path, source),
            )),
        }
    }

    fn cleanup_after_failure(
        operation: &'static str,
        path: &Path,
        temp_path: &Path,
        original: MetadataError,
    ) -> MetadataError {
        match fs::remove_file(temp_path) {
            Ok(()) => original,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => original,
            Err(source) => MetadataError::transaction_rollback(
                operation,
                path,
                original,
                MetadataError::io("remove temporary metadata file", temp_path, source),
            ),
        }
    }

    fn temp_path(path: &Path) -> Result<PathBuf, MetadataError> {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "metadata.tmp".to_string());
        let temp_name = format!(".{file_name}.tmp.{timestamp}");
        Ok(path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(temp_name))
    }

    //Shard Resolution
    pub fn resolve_shard(&self, canonical_path: &Path) -> PathBuf {
        let parent = canonical_path.parent().unwrap_or(canonical_path);
        let digest = Sha256::digest(parent.to_string_lossy().as_bytes());
        let shard_key = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();

        self.shards_dir.join(format!("dir_{shard_key}.json"))
    }

    pub fn lookup_shard(&self, canonical_path: &Path) -> Result<Option<PathBuf>, MetadataError> {
        let index = self.load_index()?;
        Ok(index.map.get(canonical_path).cloned())
    }

    // Build the entire index before replacing the old one. Never silently skip
    // an unreadable or misplaced shard: that would turn recovery into data loss.
    pub fn rebuild_index(&self, dry_run: bool) -> Result<usize, MetadataError> {
        let mut index = GlobalIndex::default();
        let entries = match fs::read_dir(&self.shards_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Do not replace an index that references a missing shard
                // directory (or an unreadable index) with an empty index.
                if !self.load_index()?.map.is_empty() {
                    return Err(MetadataError::io(
                        "read metadata shards directory",
                        &self.shards_dir,
                        e,
                    ));
                }
                if !dry_run {
                    self.save_index(&index)?;
                }
                return Ok(0);
            }
            Err(e) => {
                return Err(MetadataError::io(
                    "read metadata shards directory",
                    &self.shards_dir,
                    e,
                ));
            }
        };
        for entry in entries {
            let entry = entry
                .map_err(|e| MetadataError::io("read metadata shard entry", &self.shards_dir, e))?;
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|e| MetadataError::io("inspect metadata shard", &path, e))?;
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(|| {
                MetadataError::InvalidInput(format!("Invalid shard name: {path:?}"))
            })?;
            // Temporary files are not committed shards and cannot be recovered as such.
            if name.starts_with('.') && name.contains(".tmp.") && kind.is_file() {
                continue;
            }
            if !kind.is_file() || !name.starts_with("dir_") || !name.ends_with(".json") {
                return Err(MetadataError::InvalidInput(format!(
                    "Unexpected metadata shard entry: {path:?}"
                )));
            }
            let bytes =
                fs::read(&path).map_err(|e| MetadataError::io("read metadata shard", &path, e))?;
            let shard: ShardData =
                serde_json::from_slice(&bytes).map_err(|source| MetadataError::CorruptShard {
                    path: path.clone(),
                    source,
                })?;
            for metadata in shard.entries {
                let key = metadata.file_path;
                if !key.is_absolute() || self.resolve_shard(&key) != path {
                    return Err(MetadataError::InvalidInput(format!(
                        "Metadata path {key:?} is in the wrong shard {path:?}"
                    )));
                }
                if index.map.insert(key.clone(), path.clone()).is_some() {
                    return Err(MetadataError::InvalidInput(format!(
                        "Duplicate metadata path: {key:?}"
                    )));
                }
            }
        }
        let count = index.map.len();
        if !dry_run {
            self.save_index(&index)?;
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata_module::error::MetadataError;
    use crate::test::TestDir;

    #[test]
    fn missing_index_is_treated_as_an_empty_index() {
        let temp = TestDir::new("metadata-missing-index");
        let manager = CoreMetadataManager::from_core_dir(temp.path().to_path_buf());

        let index = manager.load_index().unwrap();
        assert_eq!(index.version, 1);
        assert!(index.map.is_empty());
    }

    #[test]
    fn invalid_index_reports_corruption_and_its_path() {
        let temp = TestDir::new("metadata-invalid-index");
        let index_path = temp.path().join("index.json");
        fs::write(&index_path, b"not json").unwrap();
        let manager = CoreMetadataManager::from_core_dir(temp.path().to_path_buf());

        let error = manager.load_index().unwrap_err();
        match error {
            MetadataError::CorruptIndex { path, .. } => assert_eq!(path, index_path),
            other => panic!("expected corrupt index error, got {other:?}"),
        }
    }

    #[test]
    fn unreadable_index_reports_an_io_error_instead_of_corruption() {
        let temp = TestDir::new("metadata-index-io-error");
        let index_path = temp.path().join("index.json");
        fs::create_dir(&index_path).unwrap();
        let manager = CoreMetadataManager::from_core_dir(temp.path().to_path_buf());

        let error = manager.load_index().unwrap_err();
        match error {
            MetadataError::Io {
                operation,
                path,
                source,
            } => {
                assert_eq!(operation, "read metadata index");
                assert_eq!(path, index_path);
                assert_eq!(source.kind(), std::io::ErrorKind::IsADirectory);
            }
            other => panic!("expected metadata index io error, got {other:?}"),
        }
    }
}
