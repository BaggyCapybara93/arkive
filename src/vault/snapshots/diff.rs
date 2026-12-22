use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::manifest::{history, load};
use super::scan::scan;
use super::{Entry, Snapshot, initialized};
use crate::error::AppError;
use crate::vault::{self, invalid, io_at};

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum ChangeKind {
    Added,
    Modified,
    Removed,
    TypeChanged,
}

#[derive(Debug, Serialize)]
struct Change {
    change: ChangeKind,
    path: String,
    previous: Option<Entry>,
    current: Option<Entry>,
}

#[derive(Debug, Serialize)]
struct DiffReport {
    snapshot: Option<String>,
    source: String,
    changes: Vec<Change>,
}

fn compare_entries(previous: &[Entry], current: &[Entry]) -> Vec<Change> {
    let previous: BTreeMap<_, _> = previous
        .iter()
        .map(|entry| (entry.path().to_owned(), entry.clone()))
        .collect();
    let current: BTreeMap<_, _> = current
        .iter()
        .map(|entry| (entry.path().to_owned(), entry.clone()))
        .collect();
    let paths: BTreeSet<_> = previous.keys().chain(current.keys()).cloned().collect();

    paths
        .into_iter()
        .filter_map(|path| {
            let old = previous.get(&path);
            let new = current.get(&path);
            let change = match (old, new) {
                (Some(old), Some(new)) if old == new => return None,
                (Some(old), Some(new)) if entry_kind(old) != entry_kind(new) => {
                    ChangeKind::TypeChanged
                }
                (Some(_), Some(_)) => ChangeKind::Modified,
                (None, Some(_)) => ChangeKind::Added,
                (Some(_), None) => ChangeKind::Removed,
                (None, None) => return None,
            };
            Some(Change {
                change,
                path,
                previous: old.cloned(),
                current: new.cloned(),
            })
        })
        .collect()
}

fn comparison_source(root: &Path, source: &Path) -> Result<PathBuf, AppError> {
    let source: PathBuf = source.components().collect();
    let metadata = io_at(
        fs::symlink_metadata(&source),
        "inspect comparison source",
        &source,
    )?;
    if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
        return Err(invalid(
            "Comparison source must be a regular file or directory, not a symlink",
        ));
    }
    let source = fs::canonicalize(&source)?;
    if source.starts_with(root) || root.starts_with(&source) {
        return Err(invalid("Comparison source and vault must not overlap"));
    }
    Ok(source)
}

#[cfg(test)]
fn build_report(
    root: &Path,
    snapshot: Option<&Snapshot>,
    source: &Path,
) -> Result<DiffReport, AppError> {
    build_report_selected(root, snapshot, Some(source), None)
}

fn build_report_selected(
    root: &Path,
    snapshot: Option<&Snapshot>,
    source: Option<&Path>,
    profile: Option<&str>,
) -> Result<DiffReport, AppError> {
    let source = match (source, profile) {
        (Some(_), Some(_)) => {
            return Err(invalid(
                "Provide either a source path or --profile, not both",
            ));
        }
        (Some(source), None) => source.to_path_buf(),
        (None, Some(profile)) => vault::profiles::source(root, profile)?,
        (None, None) => return Err(invalid("Provide a source path or --profile")),
    };
    let source = comparison_source(root, &source)?;
    let current = scan(&source)?;
    let (snapshot, changes) = match snapshot {
        Some(snapshot) => (
            Some(snapshot.id.clone()),
            compare_entries(&snapshot.manifest.entries, &current),
        ),
        None => (None, Vec::new()),
    };
    Ok(DiffReport {
        snapshot,
        source: source.display().to_string(),
        changes,
    })
}

fn entry_kind(entry: &Entry) -> &'static str {
    match entry {
        Entry::Directory { .. } => "directory",
        Entry::File { .. } => "file",
    }
}

fn print_report(report: &DiffReport, json: bool) -> Result<(), AppError> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(report).map_err(|error| invalid(error.to_string()))?
        );
        return Ok(());
    }

    let Some(snapshot) = &report.snapshot else {
        println!("No snapshots available for {:?}", report.source);
        return Ok(());
    };
    if report.changes.is_empty() {
        println!("Snapshot {snapshot} matches {:?}", report.source);
        return Ok(());
    }

    println!(
        "Snapshot {snapshot} differs from {:?}: {} change(s)",
        report.source,
        report.changes.len()
    );
    for change in &report.changes {
        let entry = change.current.as_ref().or(change.previous.as_ref());
        let kind = entry.map(entry_kind).unwrap_or("unknown");
        let path = if change.path.is_empty() {
            "."
        } else {
            &change.path
        };
        println!("{:?} {kind} {path:?}", change.change);
    }
    Ok(())
}

pub fn diff_selected(
    path: &Path,
    id: &str,
    source: Option<&Path>,
    profile: Option<&str>,
    json: bool,
) -> Result<(), AppError> {
    let root = initialized(path)?;
    let snapshot = load(&root, id)?;
    let report = build_report_selected(&root, Some(&snapshot), source, profile)?;
    print_report(&report, json)
}

pub fn status_selected(
    path: &Path,
    source: Option<&Path>,
    profile: Option<&str>,
    json: bool,
) -> Result<(), AppError> {
    let root = initialized(path)?;
    let snapshots = history(&root)?;
    let report = build_report_selected(&root, snapshots.first(), source, profile)?;
    print_report(&report, json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::snapshots::{create, tests::setup};

    #[test]
    fn diff_reports_added_modified_and_removed_entries() {
        let (_temp, vault, saves) = setup("snapshot-diff");
        fs::write(saves.join("modified.txt"), b"before").unwrap();
        fs::write(saves.join("removed.txt"), b"removed").unwrap();
        fs::create_dir(saves.join("removed-empty")).unwrap();
        create(&vault, &saves, None, false).unwrap();
        let snapshot = history(&vault).unwrap().remove(0);

        fs::write(saves.join("modified.txt"), b"after").unwrap();
        fs::remove_file(saves.join("removed.txt")).unwrap();
        fs::remove_dir(saves.join("removed-empty")).unwrap();
        fs::write(saves.join("added.txt"), b"added").unwrap();
        fs::create_dir(saves.join("added-empty")).unwrap();

        let changes = compare_entries(&snapshot.manifest.entries, &scan(&saves).unwrap());
        assert_eq!(changes.len(), 5);
        assert!(
            changes.iter().any(
                |change| change.change == ChangeKind::Modified && change.path == "modified.txt"
            )
        );
        assert!(
            changes
                .iter()
                .any(|change| change.change == ChangeKind::Removed && change.path == "removed.txt")
        );
        assert!(
            changes.iter().any(
                |change| change.change == ChangeKind::Removed && change.path == "removed-empty"
            )
        );
        assert!(
            changes
                .iter()
                .any(|change| change.change == ChangeKind::Added && change.path == "added.txt")
        );
        assert!(
            changes
                .iter()
                .any(|change| change.change == ChangeKind::Added && change.path == "added-empty")
        );
    }

    #[test]
    fn diff_reports_file_directory_replacements_as_type_changes() {
        let (_temp, vault, saves) = setup("snapshot-diff-types");
        fs::write(saves.join("replacement"), b"file").unwrap();
        create(&vault, &saves, None, false).unwrap();
        let snapshot = history(&vault).unwrap().remove(0);

        fs::remove_file(saves.join("replacement")).unwrap();
        fs::create_dir(saves.join("replacement")).unwrap();
        let changes = compare_entries(&snapshot.manifest.entries, &scan(&saves).unwrap());
        let change = changes
            .iter()
            .find(|change| change.path == "replacement")
            .unwrap();
        assert_eq!(change.change, ChangeKind::TypeChanged);
        assert_eq!(
            serde_json::to_value(change).unwrap()["change"],
            "type-changed"
        );
    }

    #[test]
    fn status_uses_the_newest_snapshot() {
        let (_temp, vault, saves) = setup("snapshot-status");
        fs::write(saves.join("save.bin"), b"before").unwrap();
        create(&vault, &saves, Some("before".into()), false).unwrap();
        fs::write(saves.join("save.bin"), b"after").unwrap();
        create(&vault, &saves, Some("after".into()), false).unwrap();

        let snapshots = history(&vault).unwrap();
        let report =
            build_report(&vault.canonicalize().unwrap(), snapshots.first(), &saves).unwrap();
        assert_eq!(report.snapshot.as_deref(), Some(snapshots[0].id.as_str()));
        assert!(report.changes.is_empty());
    }
}
