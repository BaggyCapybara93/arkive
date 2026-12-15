use std::fs;
use std::path::{Path, PathBuf};

use crate::file_module::FileManager;
use crate::file_module::error::FileManagerError;
use crate::file_validation::handlers::valid_directory;

/// Options for file removal
#[derive(Debug)]
pub struct RemoveOptions {
    pub trash: bool,
    pub dry_run: bool,
    pub verbose: bool,
}

impl<'a> FileManager<'a> {
    /// Remove files based on name pattern or extension
    pub fn remove_files(
        &self,
        pattern: &str,
        extension: Option<&str>,
        options: RemoveOptions,
    ) -> Result<(), FileManagerError> {
        let src = self.file_path.as_path();
        let trash_path = if options.trash && self.settings.enable_trash {
            Some(Self::trash_path()?)
        } else {
            None
        };
        let _guard = if let Some(trash) = trash_path.as_deref() {
            Self::acquire_paths([src, trash])
        } else {
            Self::acquire_paths([src])
        };

        valid_directory(src)?;

        let matcher = if extension.is_none() {
            Some(filename_glob(pattern)?)
        } else {
            None
        };
        let files_to_remove = Self::find_files_to_remove(src, matcher.as_ref(), extension)?;
        let progress = if !files_to_remove.is_empty() {
            FileManager::maybe_create_progress_bar(
                files_to_remove.len().max(1) as u64,
                "Removing matching files",
                self.progress.as_ref(),
            )
        } else {
            None
        };

        if files_to_remove.is_empty() {
            if options.verbose {
                println!("No files matching the pattern '{}' found", pattern);
            }
            return Ok(());
        }

        if options.dry_run {
            if options.verbose {
                println!("Dry run mode - no files will be removed:");
            }
            for file in &files_to_remove {
                if options.verbose {
                    println!("  Would remove: {:?}", file);
                }
            }
            return Ok(());
        }

        // Remove files
        for file_path in &files_to_remove {
            let metadata_keys = self.metadata_keys_for_path(file_path)?;

            if options.verbose {
                println!("Removing: {:?}", file_path);
            }

            if options.trash && self.settings.enable_trash {
                Self::trash_item(file_path)?;
            } else {
                // Permanently delete
                fs::remove_file(file_path)?;
            }

            self.remove_metadata_by_keys(&metadata_keys)?;

            if let Some(bar) = &progress {
                bar.inc(1);
            }
        }

        if let Some(bar) = progress {
            bar.finish_with_message(format!("Removed {} file(s)", files_to_remove.len()));
        }

        if options.verbose {
            println!("Removed {} file(s)", files_to_remove.len());
        }

        Ok(())
    }

    /// Find files matching the pattern or extension
    fn find_files_to_remove(
        dir: &Path,
        pattern: Option<&regex::Regex>,
        extension: Option<&str>,
    ) -> Result<Vec<PathBuf>, FileManagerError> {
        let mut files = Vec::new();

        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;

            if file_type.is_symlink() {
                continue;
            }

            if file_type.is_file() {
                let file_name = path
                    .file_name()
                    .ok_or_else(|| FileManagerError::InvalidInput("File has no name".into()))?;
                let file_name_str = file_name.to_string_lossy();

                let should_remove = if let Some(ext) = extension {
                    file_name_str.ends_with(ext)
                } else {
                    pattern.is_some_and(|matcher| matcher.is_match(&file_name_str))
                };

                if should_remove {
                    files.push(path);
                }
            } else if file_type.is_dir() {
                // Recursively search subdirectories
                let sub_files = Self::find_files_to_remove(&path, pattern, extension)?;
                files.extend(sub_files);
            }
        }

        Ok(files)
    }
}

// Filename patterns match the entire name. Only `*` and `?` are special;
// escaping everything else prevents regex syntax from broadening a removal.
fn filename_glob(pattern: &str) -> Result<regex::Regex, FileManagerError> {
    let mut expression = String::from("\\A");
    for character in pattern.chars() {
        match character {
            '*' => expression.push_str("(?s:.*)"),
            '?' => expression.push_str("(?s:.)"),
            other => expression.push_str(&regex::escape(&other.to_string())),
        }
    }
    expression.push_str("\\z");
    regex::Regex::new(&expression).map_err(|error| {
        FileManagerError::InvalidInput(format!("Invalid filename pattern: {error}"))
    })
}

#[cfg(test)]
mod tests {
    use super::{FileManager, RemoveOptions};
    use crate::settings::Settings;
    use crate::test::TestDir;

    #[test]
    fn remove_files_only_deletes_recursive_pattern_matches() {
        let temp = TestDir::new("remove-pattern");
        let nested = temp.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(temp.path().join("root.log"), b"remove").unwrap();
        std::fs::write(nested.join("nested.log"), b"remove").unwrap();
        std::fs::write(nested.join("keep.txt"), b"keep").unwrap();

        let settings = Settings::default();
        FileManager::new(temp.path(), "", &settings)
            .remove_files(
                "*.log",
                None,
                RemoveOptions {
                    trash: false,
                    dry_run: false,
                    verbose: false,
                },
            )
            .unwrap();

        assert!(!temp.path().join("root.log").exists());
        assert!(!nested.join("nested.log").exists());
        assert_eq!(std::fs::read(nested.join("keep.txt")).unwrap(), b"keep");
    }

    #[test]
    fn removal_patterns_match_whole_names_and_escape_regex_syntax() {
        let temp = TestDir::new("remove-exact-pattern");
        for name in [
            "save.log",
            "save.log.bak",
            "other-save.log",
            "saveXlog",
            "other",
        ] {
            std::fs::write(temp.path().join(name), name).unwrap();
        }
        let settings = Settings::default();
        let manager = FileManager::new(temp.path(), "", &settings);
        let options = || RemoveOptions {
            trash: false,
            dry_run: false,
            verbose: false,
        };
        manager.remove_files("save.log", None, options()).unwrap();
        assert!(!temp.path().join("save.log").exists());
        for name in ["save.log.bak", "other-save.log", "saveXlog", "other"] {
            assert!(temp.path().join(name).exists(), "{name} was removed");
        }
        manager.remove_files("save|other", None, options()).unwrap();
        assert!(temp.path().join("other").exists());
    }

    #[test]
    fn filename_globs_support_wildcards_and_literal_metacharacters() {
        use super::filename_glob;
        let glob = filename_glob("a[1]|?.log").unwrap();
        assert!(glob.is_match("a[1]|x.log"));
        assert!(!glob.is_match("a1|x.log"));
        assert!(!glob.is_match("a[1]|xy.log"));
        assert!(filename_glob("*.log").unwrap().is_match("a\nb.log"));
    }

    #[test]
    fn dry_run_remove_leaves_matching_files_untouched() {
        let temp = TestDir::new("remove-dry-run");
        let matching = temp.path().join("keep.log");
        std::fs::write(&matching, b"keep").unwrap();

        let settings = Settings::default();
        FileManager::new(temp.path(), "", &settings)
            .remove_files(
                "*.log",
                None,
                RemoveOptions {
                    trash: false,
                    dry_run: true,
                    verbose: false,
                },
            )
            .unwrap();

        assert_eq!(std::fs::read(matching).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn remove_skips_symlinked_directories_and_rejects_a_symlink_root() {
        use std::os::unix::fs::symlink;

        let temp = TestDir::new("remove-symlink");
        let source = temp.path().join("source");
        let external = temp.path().join("external");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&external).unwrap();
        std::fs::write(source.join("local.log"), b"remove").unwrap();
        std::fs::write(external.join("outside.log"), b"keep").unwrap();
        symlink(&external, source.join("linked-external")).unwrap();

        let settings = Settings::default();
        FileManager::new(&source, "", &settings)
            .remove_files(
                "*.log",
                None,
                RemoveOptions {
                    trash: false,
                    dry_run: false,
                    verbose: false,
                },
            )
            .unwrap();

        assert!(!source.join("local.log").exists());
        assert_eq!(
            std::fs::read(external.join("outside.log")).unwrap(),
            b"keep"
        );

        let root_link = temp.path().join("source-link");
        symlink(&external, &root_link).unwrap();
        assert!(
            FileManager::new(&root_link, "", &settings)
                .remove_files(
                    "*.log",
                    None,
                    RemoveOptions {
                        trash: false,
                        dry_run: false,
                        verbose: false,
                    },
                )
                .is_err()
        );
        assert_eq!(
            std::fs::read(external.join("outside.log")).unwrap(),
            b"keep"
        );
    }
}
