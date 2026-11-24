use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path};

use crate::file_module::FileManager;
use crate::file_module::error::FileManagerError;
use crate::file_module::ops::{ensure_destination_absent, move_no_replace};
use crate::file_validation::handlers::valid_directory;

impl<'a> FileManager<'a> {
    /// Rename a file or directory to the destination.
    pub fn rename_path(&self) -> Result<(), FileManagerError> {
        let _guard = self.acquire_lock();
        let src = self.file_path.as_path();
        let dst = self.file_dest.as_path();

        let dest_path = Self::canonical_destination_file(src, dst)?;
        if self.settings.dry_run {
            ensure_destination_absent(&dest_path)?;
            if self.settings.verbose {
                println!("[DRY-RUN] Would rename {:?} to {:?}", src, dest_path);
            }
            return Ok(());
        }

        let source_metadata_keys = self.metadata_keys_for_path(src)?;
        move_no_replace(src, &dest_path)?;

        if self.settings.enable_metadata {
            let manager = self.metadata_manager_for_destination(&dest_path)?;

            if dest_path.is_file() {
                self.save_metadata_for_file(&dest_path, &manager)?;
            } else if dest_path.is_dir() {
                self.save_metadata_for_directory(&dest_path, &manager)?;
            }

            self.remove_metadata_by_keys(&source_metadata_keys)?;
        }

        Ok(())
    }

    pub fn rename_matching_items(
        &self,
        pattern: Option<&str>,
        extension: Option<&str>,
        recursive: bool,
        template: &str,
    ) -> Result<(), FileManagerError> {
        let _guard = self.acquire_lock();
        let root = self.file_path.as_path();
        self.rename_matching_items_unlocked(root, pattern, extension, recursive, template)
    }

    fn rename_matching_items_unlocked(
        &self,
        root: &Path,
        pattern: Option<&str>,
        extension: Option<&str>,
        recursive: bool,
        template: &str,
    ) -> Result<(), FileManagerError> {
        valid_directory(root)?;

        let mut matched_paths = Vec::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let path = entry.path();
            let file_name = entry.file_name().to_string_lossy().to_string();

            if Self::matches_rename_target(&file_name, pattern, extension)? {
                matched_paths.push(path);
            }
        }

        matched_paths.sort();

        let mut planned = Vec::new();
        let mut destinations = HashSet::new();
        for path in matched_paths {
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| {
                    FileManagerError::InvalidInput(format!("Invalid file name: {:?}", path))
                })?;

            let new_name = Self::build_renamed_name(file_name, template)?;
            let new_path = path.parent().unwrap_or(root).join(&new_name);

            if path == new_path {
                continue;
            }

            if !destinations.insert(new_path.clone()) {
                return Err(FileManagerError::InvalidInput(format!(
                    "Multiple entries would be renamed to {new_path:?}"
                )));
            }
            ensure_destination_absent(&new_path)?;
            planned.push((path, new_path));
        }

        for (path, new_path) in planned {
            if self.settings.dry_run {
                if self.settings.verbose {
                    println!("[DRY-RUN] Would rename {:?} to {:?}", path, new_path);
                }
                continue;
            }

            let source_metadata_keys = self.metadata_keys_for_path(&path)?;
            move_no_replace(&path, &new_path)?;

            if self.settings.enable_metadata {
                let manager = self.metadata_manager_for_destination(&new_path)?;
                if new_path.is_file() {
                    self.save_metadata_for_file(&new_path, &manager)?;
                } else if new_path.is_dir() {
                    self.save_metadata_for_directory(&new_path, &manager)?;
                }
                self.remove_metadata_by_keys(&source_metadata_keys)?;
            }

            if self.settings.verbose {
                println!("Renamed {:?} to {:?}", path, new_path);
            }
        }

        if recursive {
            for entry in fs::read_dir(root)? {
                let entry = entry?;
                let path = entry.path();
                let file_type = entry.file_type()?;
                if file_type.is_dir() {
                    self.rename_matching_items_unlocked(&path, pattern, extension, true, template)?;
                }
            }
        }

        Ok(())
    }

    fn matches_rename_target(
        file_name: &str,
        pattern: Option<&str>,
        extension: Option<&str>,
    ) -> Result<bool, FileManagerError> {
        if let Some(pattern_value) = pattern {
            return Ok(Self::matches_rename_pattern(file_name, pattern_value));
        }

        if let Some(extension_value) = extension {
            let normalized = if extension_value.starts_with('.') {
                extension_value.to_string()
            } else {
                format!(".{extension_value}")
            };
            return Ok(file_name.ends_with(&normalized));
        }

        Ok(false)
    }

    fn matches_rename_pattern(file_name: &str, pattern: &str) -> bool {
        let regex_pattern = Self::rename_glob_to_regex(pattern);
        regex::Regex::new(&regex_pattern)
            .map(|regex| regex.is_match(file_name))
            .unwrap_or(false)
    }

    fn rename_glob_to_regex(pattern: &str) -> String {
        let mut regex = String::from("^");

        for ch in pattern.chars() {
            match ch {
                '*' => regex.push_str(".*"),
                '?' => regex.push('.'),
                '.' => regex.push_str("\\."),
                '+' => regex.push_str("\\+"),
                '(' | ')' | '[' | ']' | '{' | '}' | '|' | '^' | '$' | '\\' => {
                    regex.push('\\');
                    regex.push(ch);
                }
                _ => regex.push(ch),
            }
        }

        regex.push('$');
        regex
    }

    fn build_renamed_name(file_name: &str, template: &str) -> Result<String, FileManagerError> {
        let path = Path::new(file_name);
        let stem = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default()
            .to_string();
        let mut result = template.to_string();

        result = result.replace("{name}", &stem);
        result = result.replace("{ext}", &extension);
        result = result.replace("{original}", file_name);

        if result.is_empty() {
            return Err(FileManagerError::InvalidInput(
                "Rename template produced an empty file name".into(),
            ));
        }
        if !extension.is_empty() && !result.contains('.') {
            result.push('.');
            result.push_str(&extension);
        }

        let mut components = Path::new(&result).components();
        if result.contains(['/', '\\'])
            || !matches!(components.next(), Some(Component::Normal(_)))
            || components.next().is_some()
        {
            return Err(FileManagerError::InvalidInput(format!(
                "Rename template must produce a single file name: {result:?}"
            )));
        }

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::FileManager;
    use crate::settings::Settings;
    use crate::test::TestDir;

    #[test]
    fn pattern_matching_supports_globs() {
        assert!(FileManager::matches_rename_pattern("notes.txt", "*.txt"));
        assert!(FileManager::matches_rename_pattern(
            "archive.tar.gz",
            "*.gz"
        ));
        assert!(!FileManager::matches_rename_pattern("notes.txt", "*.md"));
    }

    #[test]
    fn rename_templates_preserve_extension_when_missing() {
        let renamed = FileManager::build_renamed_name("notes.txt", "prefix-{name}").unwrap();
        assert_eq!(renamed, "prefix-notes.txt");
    }

    #[test]
    fn bulk_rename_rejects_paths_in_templates_without_moving_files() {
        let temp = TestDir::new("bulk-rename-template-path");
        let source = temp.path().join("source.txt");
        std::fs::write(&source, b"source").unwrap();
        let settings = Settings::default();
        for template in [
            "../outside",
            "/tmp/outside",
            "nested/{name}",
            "nested\\{name}",
            "",
        ] {
            assert!(
                FileManager::new(temp.path(), "", &settings)
                    .rename_matching_items(Some("*.txt"), None, false, template)
                    .is_err(),
                "template {template:?}"
            );
            assert_eq!(std::fs::read(&source).unwrap(), b"source");
        }
    }

    #[test]
    fn bulk_rename_preflights_collisions_before_changing_directory() {
        let temp = TestDir::new("bulk-rename-preflight");
        let first = temp.path().join("a.txt");
        let second = temp.path().join("b.txt");
        let collision = temp.path().join("new-b.txt");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();
        std::fs::write(&collision, b"existing").unwrap();
        for dry_run in [true, false] {
            let settings = Settings {
                dry_run,
                ..Settings::default()
            };
            assert!(
                FileManager::new(temp.path(), "", &settings)
                    .rename_matching_items(Some("?.txt"), None, false, "new-{name}")
                    .is_err()
            );
            assert_eq!(std::fs::read(&first).unwrap(), b"first");
            assert_eq!(std::fs::read(&second).unwrap(), b"second");
            assert_eq!(std::fs::read(&collision).unwrap(), b"existing");
            assert!(!temp.path().join("new-a.txt").exists());
        }
    }

    #[test]
    fn bulk_rename_rejects_duplicate_planned_destinations() {
        let temp = TestDir::new("bulk-rename-duplicate");
        std::fs::write(temp.path().join("a.txt"), b"first").unwrap();
        std::fs::write(temp.path().join("b.txt"), b"second").unwrap();
        let settings = Settings::default();
        assert!(
            FileManager::new(temp.path(), "", &settings)
                .rename_matching_items(Some("*.txt"), None, false, "same")
                .is_err()
        );
        assert!(temp.path().join("a.txt").exists());
        assert!(temp.path().join("b.txt").exists());
        assert!(!temp.path().join("same.txt").exists());
    }

    #[test]
    fn single_rename_refuses_to_replace_an_existing_file() {
        let temp = TestDir::new("rename-existing-file");
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("destination.txt");
        std::fs::write(&source, b"source").unwrap();
        std::fs::write(&destination, b"keep").unwrap();

        let settings = Settings::default();
        FileManager::new(&source, &destination, &settings)
            .rename_path()
            .unwrap_err();

        assert_eq!(std::fs::read(source).unwrap(), b"source");
        assert_eq!(std::fs::read(destination).unwrap(), b"keep");
    }

    #[test]
    fn bulk_rename_refuses_to_replace_an_existing_file() {
        let temp = TestDir::new("bulk-rename-existing-file");
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("renamed-source.txt");
        std::fs::write(&source, b"source").unwrap();
        std::fs::write(&destination, b"keep").unwrap();

        let settings = Settings::default();
        FileManager::new(temp.path(), "", &settings)
            .rename_matching_items(Some("source.txt"), None, false, "renamed-{name}")
            .unwrap_err();

        assert_eq!(std::fs::read(source).unwrap(), b"source");
        assert_eq!(std::fs::read(destination).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn recursive_rename_skips_symlinked_directories() {
        use std::os::unix::fs::symlink;

        let temp = TestDir::new("rename-symlink");
        let source = temp.path().join("source");
        let external = temp.path().join("external");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&external).unwrap();
        std::fs::write(source.join("local.txt"), b"rename").unwrap();
        std::fs::write(external.join("outside.txt"), b"keep").unwrap();
        symlink(&external, source.join("linked-external")).unwrap();

        let settings = Settings::default();
        FileManager::new(&source, "", &settings)
            .rename_matching_items(Some("*.txt"), None, true, "renamed-{name}")
            .unwrap();

        assert!(source.join("renamed-local.txt").exists());
        assert_eq!(
            std::fs::read(external.join("outside.txt")).unwrap(),
            b"keep"
        );
    }
}
