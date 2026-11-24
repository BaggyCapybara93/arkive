use parking_lot::Mutex;
use std::path::Path;

use crate::metadata_module::{
    core_manager::CoreMetadataManager, error::MetadataError, local_manager::LocalMetadataManager,
    structs::Metadata,
};

pub struct MetadataManager {
    core: CoreMetadataManager,
}

// File operations can run concurrently, but the metadata index is a shared
// read-modify-write resource and needs its own short-lived critical section.
static METADATA_LOCK: Mutex<()> = Mutex::new(());

impl MetadataManager {
    pub fn new() -> Result<Self, MetadataError> {
        let core = CoreMetadataManager::new()?;
        Ok(Self { core })
    }

    pub fn rebuild_index(&self, dry_run: bool) -> Result<usize, MetadataError> {
        let _guard = METADATA_LOCK.lock();
        let _file_lock = self.core.lock(!dry_run)?;
        self.core.rebuild_index(dry_run)
    }

    pub fn init_lock(&self) -> Result<(), MetadataError> {
        let _guard = METADATA_LOCK.lock();
        let _file_lock = self.core.lock(true)?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn from_core(core: CoreMetadataManager) -> Self {
        Self { core }
    }

    pub fn update_metadata(&self, metadata: Metadata) -> Result<(), MetadataError> {
        let _guard = METADATA_LOCK.lock();
        let _file_lock = self.core.lock(true)?;
        let canonical = self.core.canonicalize(&metadata.file_path)?;

        let shard_path = self.core.resolve_shard(&canonical);

        // Check the index before creating or modifying a shard. In particular,
        // a missing index with existing shards requires explicit recovery.
        let mut index = self.core.load_index()?;

        let local = LocalMetadataManager::new(shard_path.clone());
        let previous_shard = local.load()?;
        local.upsert(Metadata {
            file_path: canonical.clone(),
            ..metadata
        })?;

        index.map.insert(canonical, shard_path.clone());
        if let Err(err) = self.core.save_index(&index) {
            return match local.save(&previous_shard) {
                Ok(()) => Err(err),
                Err(rollback) => Err(MetadataError::transaction_rollback(
                    "restore metadata shard after index update failure",
                    shard_path,
                    err,
                    rollback,
                )),
            };
        }

        Ok(())
    }

    pub fn find_metadata(&self, path: &Path) -> Result<Option<Metadata>, MetadataError> {
        let _guard = METADATA_LOCK.lock();
        let _file_lock = self.core.lock(true)?;
        let canonical = self.core.canonicalize(path)?;

        let shard_path = match self.core.lookup_shard(&canonical)? {
            Some(p) => p,
            None => return Ok(None),
        };

        let local = LocalMetadataManager::new(shard_path);
        local.get(&canonical)
    }

    /// Remove an entry by a canonical path captured before a file operation.
    /// This also works after the file has been moved or deleted.
    pub fn remove_metadata_by_key(&self, canonical_path: &Path) -> Result<bool, MetadataError> {
        let _guard = METADATA_LOCK.lock();
        let _file_lock = self.core.lock(true)?;
        let canonical = canonical_path.to_path_buf();

        // 1. Look up shard
        let shard_path = match self.core.lookup_shard(&canonical)? {
            Some(p) => p,
            None => return Ok(false),
        };

        // Load the index before changing the shard so an index read failure
        // cannot leave the shard partially updated.
        let mut index = self.core.load_index()?;

        // 2. Remove from shard
        let local = LocalMetadataManager::new(shard_path.clone());
        let previous_shard = local.load()?;
        let removed = local.remove(&canonical)?;

        // 3. Update index if removed
        if removed {
            index.map.remove(&canonical);
            if let Err(err) = self.core.save_index(&index) {
                return match local.save(&previous_shard) {
                    Ok(()) => Err(err),
                    Err(rollback) => Err(MetadataError::transaction_rollback(
                        "restore metadata shard after index removal failure",
                        shard_path,
                        err,
                        rollback,
                    )),
                };
            }
        }

        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata_module::{error::MetadataError, handler::MetadataHandler};
    use crate::test::TestDir;
    use std::fs;

    #[test]
    fn dry_run_rebuild_does_not_initialize_the_lock() {
        let temp = TestDir::new("metadata-dry-lock");
        let core = temp.path().join("core");
        fs::create_dir_all(core.join("shards")).unwrap();
        let manager = MetadataManager::from_core(CoreMetadataManager::from_core_dir(core.clone()));
        let error = manager.rebuild_index(true).unwrap_err();
        assert!(error.to_string().contains("metadata-init-lock"));
        assert!(!core.join(".metadata.lock").exists());
        manager.init_lock().unwrap();
        assert_eq!(manager.rebuild_index(true).unwrap(), 0);
        assert!(!core.join("index.json").exists());
    }

    // Run as a child of `metadata_operations_wait_for_another_process`.
    #[test]
    fn metadata_lock_child() {
        let Some(root) = std::env::var_os("ARKIVE_TEST_METADATA_LOCK_CHILD") else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.join("core/.metadata.lock"))
            .unwrap();
        assert!(matches!(
            lock.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        fs::write(root.join("child-ready"), b"ready").unwrap();
        let manager =
            MetadataManager::from_core(CoreMetadataManager::from_core_dir(root.join("core")));
        manager
            .update_metadata(MetadataHandler::collect_file(root.join("child-save")).unwrap())
            .unwrap();
    }

    #[test]
    fn metadata_operations_wait_for_another_process() {
        use std::{
            process::{Command, Stdio},
            thread,
            time::{Duration, Instant},
        };
        let temp = TestDir::new("metadata-process-lock");
        let root = temp.path();
        fs::write(root.join("child-save"), b"child").unwrap();
        let core = CoreMetadataManager::from_core_dir(root.join("core"));
        let held = core.lock(true).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "metadata_module::manager::tests::metadata_lock_child",
                "--nocapture",
            ])
            .env("ARKIVE_TEST_METADATA_LOCK_CHILD", root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !root.join("child-ready").exists() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "child exited before reporting lock contention"
            );
            assert!(
                Instant::now() < deadline,
                "child did not report lock contention"
            );
            thread::sleep(Duration::from_millis(10));
        }
        // Give the child time to enter update_metadata and verify it cannot
        // publish while this process still holds the lock.
        let blocked_until = Instant::now() + Duration::from_millis(200);
        while Instant::now() < blocked_until {
            assert!(
                child.try_wait().unwrap().is_none(),
                "child bypassed the metadata lock"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!root.join("core/index.json").exists());
        drop(held);
        assert!(child.wait().unwrap().success());
        let manager = MetadataManager::from_core(core);
        assert!(
            manager
                .find_metadata(&root.join("child-save"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn failed_index_update_restores_the_previous_shard() {
        let temp = TestDir::new("metadata-update-rollback");
        let source = temp.path().join("save.dat");
        fs::write(&source, b"save data").unwrap();

        let core_dir = temp.path().join("core");
        fs::create_dir_all(core_dir.join("shards")).unwrap();
        fs::create_dir(core_dir.join("index.json")).unwrap();

        let manager = MetadataManager::from_core(CoreMetadataManager::from_core_dir(core_dir));
        let canonical = fs::canonicalize(&source).unwrap();
        let shard_path = manager.core.resolve_shard(&canonical);
        let metadata = MetadataHandler::collect_file(&source).unwrap();

        let error = manager.update_metadata(metadata).unwrap_err();
        assert!(matches!(error, MetadataError::Io { .. }));
        assert!(!shard_path.exists());
    }

    #[test]
    fn failed_index_read_does_not_remove_the_shard() {
        let temp = TestDir::new("metadata-remove-index-read");
        let source = temp.path().join("save.dat");
        fs::write(&source, b"save data").unwrap();

        let core_dir = temp.path().join("core");
        let manager =
            MetadataManager::from_core(CoreMetadataManager::from_core_dir(core_dir.clone()));
        manager
            .update_metadata(MetadataHandler::collect_file(&source).unwrap())
            .unwrap();

        let canonical = fs::canonicalize(&source).unwrap();
        let shard_path = manager.core.resolve_shard(&canonical);
        let index_path = core_dir.join("index.json");
        fs::remove_file(&index_path).unwrap();
        fs::create_dir(&index_path).unwrap();

        let error = manager.remove_metadata_by_key(&canonical).unwrap_err();
        assert!(matches!(error, MetadataError::Io { .. }));
        assert!(shard_path.exists());
    }

    #[test]
    fn rebuild_recovers_corrupt_index_and_dry_run_does_not_replace_it() {
        let temp = TestDir::new("metadata-rebuild");
        let source = temp.path().join("save.dat");
        fs::write(&source, b"save data").unwrap();
        let core_dir = temp.path().join("core");
        let manager =
            MetadataManager::from_core(CoreMetadataManager::from_core_dir(core_dir.clone()));
        manager
            .update_metadata(MetadataHandler::collect_file(&source).unwrap())
            .unwrap();
        let index = core_dir.join("index.json");
        fs::write(&index, b"broken").unwrap();

        assert_eq!(manager.rebuild_index(true).unwrap(), 1);
        assert_eq!(fs::read(&index).unwrap(), b"broken");
        assert_eq!(manager.rebuild_index(false).unwrap(), 1);
        assert!(manager.find_metadata(&source).unwrap().is_some());
    }

    #[test]
    fn rebuild_refuses_corrupt_shard_without_replacing_index() {
        let temp = TestDir::new("metadata-rebuild-corrupt");
        let source = temp.path().join("save.dat");
        fs::write(&source, b"save data").unwrap();
        let core_dir = temp.path().join("core");
        let manager =
            MetadataManager::from_core(CoreMetadataManager::from_core_dir(core_dir.clone()));
        manager
            .update_metadata(MetadataHandler::collect_file(&source).unwrap())
            .unwrap();
        let index = core_dir.join("index.json");
        let original = fs::read(&index).unwrap();
        let shard = manager
            .core
            .resolve_shard(&fs::canonicalize(source).unwrap());
        fs::write(shard, b"broken").unwrap();

        assert!(matches!(
            manager.rebuild_index(false),
            Err(MetadataError::CorruptShard { .. })
        ));
        assert_eq!(fs::read(index).unwrap(), original);
    }

    #[test]
    fn missing_index_with_shards_requires_rebuild_before_an_update() {
        let temp = TestDir::new("metadata-missing-index-recovery");
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        fs::write(&first, b"first").unwrap();
        fs::write(&second, b"second").unwrap();
        let core_dir = temp.path().join("core");
        let manager =
            MetadataManager::from_core(CoreMetadataManager::from_core_dir(core_dir.clone()));
        manager
            .update_metadata(MetadataHandler::collect_file(&first).unwrap())
            .unwrap();
        let shard = manager
            .core
            .resolve_shard(&fs::canonicalize(&first).unwrap());
        let original = fs::read(&shard).unwrap();
        fs::remove_file(core_dir.join("index.json")).unwrap();

        assert!(matches!(
            manager.find_metadata(&first),
            Err(MetadataError::MissingIndex { .. })
        ));
        assert!(matches!(
            manager.update_metadata(MetadataHandler::collect_file(&second).unwrap()),
            Err(MetadataError::MissingIndex { .. })
        ));
        assert_eq!(fs::read(&shard).unwrap(), original);
        assert_eq!(manager.rebuild_index(false).unwrap(), 1);
        manager
            .update_metadata(MetadataHandler::collect_file(&second).unwrap())
            .unwrap();
        assert!(manager.find_metadata(&first).unwrap().is_some());
        assert!(manager.find_metadata(&second).unwrap().is_some());
    }
}
