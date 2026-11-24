use parking_lot::Mutex;
use std::{
    fs,
    path::{Path, PathBuf},
};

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
        let count = self.core.rebuild_index(dry_run)?;
        if !dry_run {
            self.core.finish_update()?;
        }
        Ok(count)
    }

    pub fn init_lock(&self) -> Result<(), MetadataError> {
        let _guard = METADATA_LOCK.lock();
        let _file_lock = self.core.lock(true)?;
        Ok(())
    }

    pub fn cleanup_temporary_files(&self, dry_run: bool) -> Result<Vec<PathBuf>, MetadataError> {
        let _guard = METADATA_LOCK.lock();
        let _file_lock = self.core.lock(!dry_run)?;
        self.core.check_pending()?;
        // Refuse cleanup when a missing or unreadable index requires recovery.
        self.core.load_index()?;
        let paths = self.core.temporary_files()?;
        if !dry_run {
            for (index, path) in paths.iter().enumerate() {
                fs::remove_file(path).map_err(|source| MetadataError::PartialCleanup {
                    path: path.clone(),
                    removed: paths[..index].to_vec(),
                    source,
                })?;
            }
        }
        Ok(paths)
    }

    #[cfg(test)]
    pub(crate) fn from_core(core: CoreMetadataManager) -> Self {
        Self { core }
    }

    pub fn update_metadata(&self, metadata: Metadata) -> Result<(), MetadataError> {
        let _guard = METADATA_LOCK.lock();
        let _file_lock = self.core.lock(true)?;
        self.core.check_pending()?;
        let canonical = self.core.canonicalize(&metadata.file_path)?;

        let shard_path = self.core.resolve_shard(&canonical);

        // Check the index before creating or modifying a shard. In particular,
        // a missing index with existing shards requires explicit recovery.
        let mut index = self.core.load_index()?;

        let local = LocalMetadataManager::new(shard_path.clone());
        let previous_shard = local.load()?;
        self.core.begin_update()?;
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

        self.core.finish_update()
    }

    pub fn find_metadata(&self, path: &Path) -> Result<Option<Metadata>, MetadataError> {
        let _guard = METADATA_LOCK.lock();
        let _file_lock = self.core.lock(true)?;
        self.core.check_pending()?;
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
        self.core.check_pending()?;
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
        self.core.begin_update()?;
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

        self.core.finish_update()?;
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
    fn interrupted_update_child() {
        let Some(root) = std::env::var_os("ARKIVE_TEST_METADATA_INTERRUPTED_CHILD") else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        let core = CoreMetadataManager::from_core_dir(root.join("core"));
        let _lock = core.lock(true).unwrap();
        core.begin_update().unwrap();
        let source = root.join("child-save");
        let canonical = fs::canonicalize(&source).unwrap();
        LocalMetadataManager::new(core.resolve_shard(&canonical))
            .upsert(Metadata {
                file_path: canonical,
                ..MetadataHandler::collect_file(source).unwrap()
            })
            .unwrap();
        fs::write(root.join("child-ready"), b"ready").unwrap();
        loop {
            std::thread::park();
        }
    }

    #[test]
    fn killed_writer_leaves_detectable_and_recoverable_update() {
        use std::{
            process::{Command, Stdio},
            thread,
            time::{Duration, Instant},
        };
        let temp = TestDir::new("metadata-killed-writer");
        let root = temp.path();
        let first = root.join("first");
        fs::write(&first, b"first").unwrap();
        fs::write(root.join("child-save"), b"second").unwrap();
        let manager =
            MetadataManager::from_core(CoreMetadataManager::from_core_dir(root.join("core")));
        manager
            .update_metadata(MetadataHandler::collect_file(&first).unwrap())
            .unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "metadata_module::manager::tests::interrupted_update_child",
                "--nocapture",
            ])
            .env("ARKIVE_TEST_METADATA_INTERRUPTED_CHILD", root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !root.join("child-ready").exists() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "child exited before interruption point"
            );
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child did not reach interruption point");
            }
            thread::sleep(Duration::from_millis(10));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(matches!(
            manager.find_metadata(&first),
            Err(MetadataError::InterruptedUpdate { .. })
        ));
        assert_eq!(manager.rebuild_index(false).unwrap(), 2);
        assert!(
            manager
                .find_metadata(&root.join("child-save"))
                .unwrap()
                .is_some()
        );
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

    #[test]
    fn interrupted_shard_update_requires_rebuild_before_metadata_operations() {
        let temp = TestDir::new("metadata-interrupted-update");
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
        let canonical = fs::canonicalize(&second).unwrap();
        manager.core.begin_update().unwrap();
        let shard = LocalMetadataManager::new(manager.core.resolve_shard(&canonical));
        shard
            .upsert(Metadata {
                file_path: canonical.clone(),
                ..MetadataHandler::collect_file(&second).unwrap()
            })
            .unwrap();

        assert!(matches!(
            manager.find_metadata(&first),
            Err(MetadataError::InterruptedUpdate { .. })
        ));
        assert!(matches!(
            manager.remove_metadata_by_key(&canonical),
            Err(MetadataError::InterruptedUpdate { .. })
        ));
        assert!(matches!(
            manager.update_metadata(MetadataHandler::collect_file(&second).unwrap()),
            Err(MetadataError::InterruptedUpdate { .. })
        ));
        assert_eq!(manager.rebuild_index(true).unwrap(), 2);
        assert!(core_dir.join(".metadata.pending").exists());
        assert_eq!(manager.rebuild_index(false).unwrap(), 2);
        assert!(!core_dir.join(".metadata.pending").exists());
        assert!(manager.find_metadata(&first).unwrap().is_some());
        assert!(manager.find_metadata(&second).unwrap().is_some());
    }

    #[test]
    fn recovery_handles_an_interruption_before_the_first_shard() {
        let temp = TestDir::new("metadata-interrupted-first-update");
        let core = CoreMetadataManager::from_core_dir(temp.path().join("core"));
        let manager = MetadataManager::from_core(core);
        manager.init_lock().unwrap();
        manager.core.begin_update().unwrap();
        assert_eq!(manager.rebuild_index(true).unwrap(), 0);
        assert_eq!(manager.rebuild_index(false).unwrap(), 0);
        manager.core.check_pending().unwrap();
    }

    #[test]
    fn interrupted_removal_rebuilds_the_index_from_remaining_shards() {
        let temp = TestDir::new("metadata-interrupted-removal");
        let source = temp.path().join("save");
        fs::write(&source, b"save").unwrap();
        let manager = MetadataManager::from_core(CoreMetadataManager::from_core_dir(
            temp.path().join("core"),
        ));
        manager
            .update_metadata(MetadataHandler::collect_file(&source).unwrap())
            .unwrap();
        let canonical = fs::canonicalize(&source).unwrap();
        manager.core.begin_update().unwrap();
        assert!(
            LocalMetadataManager::new(manager.core.resolve_shard(&canonical))
                .remove(&canonical)
                .unwrap()
        );
        assert!(matches!(
            manager.find_metadata(&source),
            Err(MetadataError::InterruptedUpdate { .. })
        ));
        assert_eq!(manager.rebuild_index(false).unwrap(), 0);
        assert!(manager.find_metadata(&source).unwrap().is_none());
    }

    #[test]
    fn failed_rebuild_preserves_the_interrupted_update_marker() {
        let temp = TestDir::new("metadata-interrupted-corrupt");
        let source = temp.path().join("save");
        fs::write(&source, b"save").unwrap();
        let core_dir = temp.path().join("core");
        let manager =
            MetadataManager::from_core(CoreMetadataManager::from_core_dir(core_dir.clone()));
        manager
            .update_metadata(MetadataHandler::collect_file(&source).unwrap())
            .unwrap();
        manager.core.begin_update().unwrap();
        let shard = manager
            .core
            .resolve_shard(&fs::canonicalize(source).unwrap());
        fs::write(shard, b"broken").unwrap();
        assert!(matches!(
            manager.rebuild_index(false),
            Err(MetadataError::CorruptShard { .. })
        ));
        assert!(core_dir.join(".metadata.pending").exists());
    }

    #[test]
    fn rebuild_does_not_replace_nonempty_index_if_shard_directory_is_missing() {
        let temp = TestDir::new("metadata-rebuild-missing-shards");
        let source = temp.path().join("save");
        fs::write(&source, b"save").unwrap();
        let core_dir = temp.path().join("core");
        let manager =
            MetadataManager::from_core(CoreMetadataManager::from_core_dir(core_dir.clone()));
        manager
            .update_metadata(MetadataHandler::collect_file(source).unwrap())
            .unwrap();
        let original = fs::read(core_dir.join("index.json")).unwrap();
        fs::rename(core_dir.join("shards"), temp.path().join("saved-shards")).unwrap();
        assert!(manager.rebuild_index(false).is_err());
        assert_eq!(fs::read(core_dir.join("index.json")).unwrap(), original);
    }

    #[test]
    fn temporary_cleanup_previews_and_removes_only_owned_regular_files() {
        let temp = TestDir::new("metadata-cleanup");
        let source = temp.path().join("save");
        fs::write(&source, b"save").unwrap();
        let core = temp.path().join("core");
        let manager = MetadataManager::from_core(CoreMetadataManager::from_core_dir(core.clone()));
        manager
            .update_metadata(MetadataHandler::collect_file(&source).unwrap())
            .unwrap();
        let index_temp = core.join(".index.json.tmp.123");
        let shard_temp = core
            .join("shards")
            .join(format!(".dir_{}.json.tmp.456", "a".repeat(64)));
        let unrelated = core.join("shards/.dir_not-a-hash.json.tmp.456");
        let wrong_timestamp = core.join(".index.json.tmp.backup");
        for path in [&index_temp, &shard_temp, &unrelated, &wrong_timestamp] {
            fs::write(path, b"content").unwrap();
        }
        #[cfg(unix)]
        {
            let symlink = core
                .join("shards")
                .join(format!(".dir_{}.json.tmp.789", "b".repeat(64)));
            std::os::unix::fs::symlink(&source, &symlink).unwrap();
        }
        let preview = manager.cleanup_temporary_files(true).unwrap();
        assert_eq!(preview.len(), 2);
        assert!(preview.contains(&index_temp) && preview.contains(&shard_temp));
        assert!(index_temp.exists() && shard_temp.exists());
        assert_eq!(manager.cleanup_temporary_files(false).unwrap(), preview);
        assert!(!index_temp.exists() && !shard_temp.exists());
        assert!(unrelated.exists() && wrong_timestamp.exists() && source.exists());
        assert!(manager.find_metadata(&source).unwrap().is_some());
        #[cfg(unix)]
        assert!(
            fs::symlink_metadata(
                core.join("shards")
                    .join(format!(".dir_{}.json.tmp.789", "b".repeat(64)))
            )
            .unwrap()
            .file_type()
            .is_symlink()
        );
    }

    #[test]
    fn cleanup_requires_recovery_before_removing_temporary_files() {
        let temp = TestDir::new("metadata-cleanup-pending");
        let source = temp.path().join("save");
        fs::write(&source, b"save").unwrap();
        let core = temp.path().join("core");
        let manager = MetadataManager::from_core(CoreMetadataManager::from_core_dir(core.clone()));
        manager
            .update_metadata(MetadataHandler::collect_file(source).unwrap())
            .unwrap();
        let temporary = core.join(".index.json.tmp.123");
        fs::write(&temporary, b"recoverable").unwrap();
        manager.core.begin_update().unwrap();
        assert!(matches!(
            manager.cleanup_temporary_files(false),
            Err(MetadataError::InterruptedUpdate { .. })
        ));
        assert!(temporary.exists());
        manager.rebuild_index(false).unwrap();
        fs::write(core.join("index.json"), b"bad index").unwrap();
        assert!(matches!(
            manager.cleanup_temporary_files(false),
            Err(MetadataError::CorruptIndex { .. })
        ));
        assert!(temporary.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_refuses_a_symlinked_shard_directory() {
        let temp = TestDir::new("metadata-cleanup-symlink-dir");
        let core = temp.path().join("core");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&core).unwrap();
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, core.join("shards")).unwrap();
        let target = outside.join(format!(".dir_{}.json.tmp.123", "a".repeat(64)));
        fs::write(&target, b"do not remove").unwrap();
        fs::write(core.join("index.json"), b"{\"version\":1,\"map\":{}}").unwrap();
        let manager = MetadataManager::from_core(CoreMetadataManager::from_core_dir(core));
        assert!(manager.cleanup_temporary_files(false).is_err());
        assert_eq!(fs::read(target).unwrap(), b"do not remove");
    }
}
