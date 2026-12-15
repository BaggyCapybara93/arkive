use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::file_module::error::FileManagerError;
use crate::file_module::manager::FileManager;
use crate::file_validation::hash::hash_file;
use sha2::{Digest, Sha256};

const SAMPLE_BYTES: usize = 4096;
const MAX_SAMPLE_WORKERS: usize = 4;
const MIN_SAMPLES_PER_WORKER: usize = 32;

fn hex_digest(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn sample_fingerprint(path: &Path, size: u64) -> Result<String, FileManagerError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    hasher.update(size.to_le_bytes());
    let mut sample = [0u8; SAMPLE_BYTES];
    file.read_exact(&mut sample)?;
    hasher.update(sample);
    if size > SAMPLE_BYTES as u64 {
        file.seek(SeekFrom::End(-(SAMPLE_BYTES as i64)))?;
        file.read_exact(&mut sample)?;
        hasher.update(sample);
    }
    Ok(hex_digest(hasher.finalize().as_slice()))
}

fn sample_fingerprints(files: &[PathBuf], size: u64) -> Result<Vec<String>, FileManagerError> {
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    let workers = available
        .min(MAX_SAMPLE_WORKERS)
        .min((files.len() / MIN_SAMPLES_PER_WORKER).max(1));
    if workers == 1 {
        return files
            .iter()
            .map(|path| sample_fingerprint(path, size))
            .collect();
    }
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for chunk in files.chunks(files.len().div_ceil(workers)) {
            handles.push(scope.spawn(move || {
                chunk
                    .iter()
                    .map(|path| sample_fingerprint(path, size))
                    .collect::<Result<Vec<_>, _>>()
            }));
        }
        let mut results = Vec::with_capacity(files.len());
        for handle in handles {
            let chunk = handle.join().map_err(|_| {
                FileManagerError::Io(std::io::Error::other("duplicate sampling worker panicked"))
            })??;
            results.extend(chunk);
        }
        Ok(results)
    })
}

#[derive(Debug, PartialEq, Eq)]
struct Removal {
    path: PathBuf,
    retained: PathBuf,
    size: u64,
}

fn collect_files(
    dir: &Path,
    groups: &mut BTreeMap<u64, Vec<PathBuf>>,
) -> Result<(), FileManagerError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_files(&entry.path(), groups)?;
        } else if file_type.is_file() {
            groups
                .entry(entry.metadata()?.len())
                .or_default()
                .push(entry.path());
        }
    }
    Ok(())
}

// Sort paths before hashing so the first matching path is always the retained copy.
fn build_plan(
    dir: &Path,
    mut hash: impl FnMut(&Path) -> Result<String, FileManagerError>,
    make_progress: impl FnOnce(u64) -> Option<indicatif::ProgressBar>,
) -> Result<Vec<Removal>, FileManagerError> {
    let mut groups = BTreeMap::new();
    collect_files(dir, &mut groups)?;
    let candidates: u64 = groups
        .values()
        .filter(|files| files.len() > 1)
        .map(|files| files.len() as u64)
        .sum();
    let progress = make_progress(candidates);
    let mut plan = Vec::new();
    for (size, mut files) in groups {
        if files.len() < 2 {
            continue;
        }
        files.sort();
        let mut sample_groups: HashMap<String, Vec<PathBuf>> = HashMap::new();
        // Tiny files are fully hashed directly instead of reading them twice.
        let fingerprints = if size <= (SAMPLE_BYTES * 2) as u64 {
            vec![String::new(); files.len()]
        } else {
            sample_fingerprints(&files, size)?
        };
        for (path, fingerprint) in files.into_iter().zip(fingerprints) {
            sample_groups.entry(fingerprint).or_default().push(path);
        }
        for candidates in sample_groups.values_mut() {
            if candidates.len() == 1 {
                if let Some(bar) = &progress {
                    bar.inc(1);
                }
                continue;
            }
            let mut seen: HashMap<String, PathBuf> = HashMap::new();
            for path in candidates.drain(..) {
                let digest = hash(&path)?;
                if let Some(bar) = &progress {
                    bar.inc(1);
                }
                if let Some(retained) = seen.get(&digest) {
                    plan.push(Removal {
                        path,
                        retained: retained.clone(),
                        size,
                    });
                } else {
                    seen.insert(digest, path);
                }
            }
        }
    }
    if let Some(bar) = progress {
        bar.finish_with_message("Duplicate scan complete");
    }
    plan.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(plan)
}

impl<'a> FileManager<'a> {
    /// Plan and remove duplicate files recursively, retaining the smallest path in each group.
    pub fn folder_deduplication(&self, to_trash: bool) -> Result<(), FileManagerError> {
        let src = self.file_path.as_path();
        crate::file_validation::handlers::valid_directory(src)?;
        let plan = build_plan(
            src,
            |path| {
                let path = path.to_str().ok_or_else(|| {
                    FileManagerError::InvalidInput("Invalid UTF-8 file path".into())
                })?;
                Ok(hash_file(path)?)
            },
            |candidates| {
                FileManager::maybe_create_progress_bar(
                    candidates,
                    "Checking duplicate candidates",
                    self.progress.as_ref(),
                )
            },
        )?;
        let bytes: u128 = plan.iter().map(|entry| u128::from(entry.size)).sum();
        let trash = to_trash && self.settings.enable_trash;
        println!("Duplicate removal plan ({} file(s)):", plan.len());
        for entry in &plan {
            println!(
                "  Remove {:?} ({} bytes); retain {:?}",
                entry.path, entry.size, entry.retained
            );
        }
        println!("Estimated logical space savings: {} bytes", bytes);
        if trash && !plan.is_empty() {
            println!("Files moved to trash still occupy space until trash is emptied.");
        }
        if !self.settings.dry_run {
            for entry in plan {
                self.delete_path(entry.path, false, to_trash)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::FileManager;
    use crate::settings::Settings;
    use crate::test::TestDir;

    #[test]
    fn sample_batch_preserves_order_and_reports_read_errors() {
        use super::{sample_fingerprint, sample_fingerprints};
        let temp = TestDir::new("dedup-parallel-samples");
        let mut files = Vec::new();
        for index in 0..128 {
            let path = temp.path().join(format!("{index:03}"));
            std::fs::write(&path, vec![index as u8; 12_000]).unwrap();
            files.push(path);
        }
        let expected: Vec<_> = files
            .iter()
            .map(|path| sample_fingerprint(path, 12_000).unwrap())
            .collect();
        assert_eq!(sample_fingerprints(&files, 12_000).unwrap(), expected);
        std::fs::remove_file(&files[64]).unwrap();
        assert!(sample_fingerprints(&files, 12_000).is_err());
    }

    #[test]
    fn plan_hashes_only_shared_sizes_and_selects_paths_deterministically() {
        use super::build_plan;
        let temp = TestDir::new("dedup-plan");
        std::fs::create_dir(temp.path().join("nested")).unwrap();
        for name in ["z", "nested/b", "a"] {
            std::fs::write(temp.path().join(name), b"same").unwrap();
        }
        std::fs::write(temp.path().join("different"), b"diff").unwrap();
        std::fs::write(temp.path().join("unique"), b"unique-size").unwrap();
        let mut hashed = Vec::new();
        let plan = build_plan(
            temp.path(),
            |path| {
                hashed.push(path.to_path_buf());
                Ok(crate::file_validation::hash::hash_file(
                    path.to_str().unwrap(),
                )?)
            },
            |_| None,
        )
        .unwrap();
        assert_eq!(hashed.len(), 4);
        assert!(!hashed.contains(&temp.path().join("unique")));
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].path, temp.path().join("nested/b"));
        assert_eq!(plan[1].path, temp.path().join("z"));
        assert!(
            plan.iter()
                .all(|item| item.retained == temp.path().join("a") && item.size == 4)
        );
        assert_eq!(plan.iter().map(|item| item.size).sum::<u64>(), 8);
    }

    #[test]
    fn sample_collisions_still_require_a_full_hash_match() {
        use super::build_plan;
        let temp = TestDir::new("dedup-sample-collision");
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        let mut first = vec![b'x'; 12_000];
        let mut second = first.clone();
        first[6_000] = b'a';
        second[6_000] = b'b';
        std::fs::write(&a, first).unwrap();
        std::fs::write(&b, second).unwrap();
        let plan = build_plan(
            temp.path(),
            |path| {
                Ok(crate::file_validation::hash::hash_file(
                    path.to_str().unwrap(),
                )?)
            },
            |_| None,
        )
        .unwrap();
        assert!(plan.is_empty());
    }

    #[test]
    fn candidate_progress_waits_for_full_hashes() {
        let temp = TestDir::new("dedup-progress");
        std::fs::write(temp.path().join("a"), b"same").unwrap();
        std::fs::write(temp.path().join("b"), b"same").unwrap();
        let bar = indicatif::ProgressBar::hidden();
        let mut calls = 0;
        super::build_plan(
            temp.path(),
            |_| {
                assert_eq!(bar.position(), calls);
                assert!(bar.position() < bar.length().unwrap());
                calls += 1;
                Ok("same".into())
            },
            |count| {
                bar.set_length(count);
                Some(bar.clone())
            },
        )
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(bar.position(), 2);
    }

    #[test]
    fn dry_run_preserves_files_and_real_run_keeps_smallest_path() {
        let temp = TestDir::new("dedup-execute");
        let first = temp.path().join("a");
        let last = temp.path().join("z");
        std::fs::write(&last, b"same").unwrap();
        std::fs::write(&first, b"same").unwrap();
        let mut settings = Settings {
            dry_run: true,
            ..Settings::default()
        };
        FileManager::new(temp.path(), "", &settings)
            .folder_deduplication(false)
            .unwrap();
        assert!(first.exists() && last.exists());
        settings.dry_run = false;
        FileManager::new(temp.path(), "", &settings)
            .folder_deduplication(false)
            .unwrap();
        assert_eq!(std::fs::read(first).unwrap(), b"same");
        assert!(!last.exists());
    }

    #[cfg(unix)]
    #[test]
    fn deduplication_skips_symlinked_directories() {
        use std::os::unix::fs::symlink;

        let temp = TestDir::new("dedup-symlink");
        let source = temp.path().join("source");
        let external = temp.path().join("external");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&external).unwrap();
        std::fs::write(source.join("original.txt"), b"same").unwrap();
        std::fs::write(external.join("outside.txt"), b"same").unwrap();
        symlink(&external, source.join("linked-external")).unwrap();

        let settings = Settings::default();
        FileManager::new(&source, "", &settings)
            .folder_deduplication(false)
            .unwrap();

        assert_eq!(
            std::fs::read(external.join("outside.txt")).unwrap(),
            b"same"
        );
    }
}
