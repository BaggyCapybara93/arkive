use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::maintenance::{audit, require_auditable};
use super::manifest::history;
use super::storage::valid_id;
use super::{Snapshot, initialized};
use crate::error::AppError;
use crate::vault::{self, CONTROL, VaultLock, combine, invalid, io_at, require_directory};

#[derive(Debug, Serialize)]
struct PrunedSnapshot {
    id: String,
    created_at: DateTime<Utc>,
    label: Option<String>,
}

#[derive(Debug, Serialize)]
struct PruneReport {
    vault: String,
    dry_run: bool,
    keep_last: usize,
    older_than_days: Option<u64>,
    protected: Vec<String>,
    retained: usize,
    removed: Vec<PrunedSnapshot>,
}

#[derive(Debug)]
struct PrunePlan {
    report: PruneReport,
}

fn prune_plan(
    root: &Path,
    snapshots: &[Snapshot],
    keep_last: usize,
    older_than_days: Option<u64>,
    protected: &[String],
    dry_run: bool,
) -> Result<PrunePlan, AppError> {
    if keep_last == 0 {
        return Err(invalid("--keep-last must be at least 1"));
    }

    let snapshot_ids: BTreeSet<_> = snapshots
        .iter()
        .map(|snapshot| snapshot.id.as_str())
        .collect();
    let mut protected_ids = BTreeSet::new();
    for id in protected {
        if !valid_id(id) {
            return Err(invalid(format!(
                "Protected snapshot ID must be 64 lowercase hexadecimal characters: {id:?}"
            )));
        }
        if !snapshot_ids.contains(id.as_str()) {
            return Err(invalid(format!("Protected snapshot was not found: {id}")));
        }
        protected_ids.insert(id.clone());
    }

    let retained_ids: BTreeSet<_> = snapshots
        .iter()
        .take(keep_last)
        .map(|snapshot| snapshot.id.as_str())
        .chain(protected_ids.iter().map(String::as_str))
        .collect();
    let cutoff = older_than_days
        .map(|days| Utc::now() - chrono::Duration::days(days.min(i64::MAX as u64) as i64));
    let removed: Vec<_> = snapshots
        .iter()
        .rev()
        .filter(|snapshot| {
            !retained_ids.contains(snapshot.id.as_str())
                && (cutoff.is_none_or(|cutoff| snapshot.manifest.created_at < cutoff))
        })
        .map(|snapshot| PrunedSnapshot {
            id: snapshot.id.clone(),
            created_at: snapshot.manifest.created_at,
            label: snapshot.manifest.label.clone(),
        })
        .collect();

    Ok(PrunePlan {
        report: PruneReport {
            vault: root.display().to_string(),
            dry_run,
            keep_last,
            older_than_days,
            protected: protected_ids.into_iter().collect(),
            retained: snapshots.len() - removed.len(),
            removed,
        },
    })
}

fn print_prune(report: &PruneReport, json: bool) -> Result<(), AppError> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(report)
                .map_err(|error| invalid(format!("Could not encode prune report: {error}")))?
        );
        return Ok(());
    }

    if report.dry_run {
        println!(
            "[DRY-RUN] Would remove {} snapshot(s) from {:?}; {} would remain",
            report.removed.len(),
            report.vault,
            report.retained
        );
    } else {
        println!(
            "Pruned {} snapshot(s) from {:?}; {} remain",
            report.removed.len(),
            report.vault,
            report.retained
        );
    }
    for snapshot in &report.removed {
        println!(
            "{}  {}  label={:?}",
            snapshot.id,
            snapshot.created_at.to_rfc3339(),
            snapshot.label.as_deref().unwrap_or("")
        );
    }
    Ok(())
}

pub fn prune(
    path: &Path,
    keep_last: usize,
    older_than_days: Option<u64>,
    protected: &[String],
    dry_run: bool,
    json: bool,
) -> Result<(), AppError> {
    let root = initialized(path)?;
    if dry_run {
        vault::ensure_unlocked(&root)?;
        let audit = audit(&root)?;
        require_auditable(&audit)?;
        let plan = prune_plan(
            &root,
            &history(&root)?,
            keep_last,
            older_than_days,
            protected,
            true,
        )?;
        return print_prune(&plan.report, json);
    }

    let lock = VaultLock::acquire(&root)?;
    let mut report = None;
    let result = (|| {
        initialized(&root)?;
        let audit = audit(&root)?;
        require_auditable(&audit)?;
        let snapshots = history(&root)?;
        let plan = prune_plan(
            &root,
            &snapshots,
            keep_last,
            older_than_days,
            protected,
            false,
        )?;

        for snapshot in &plan.report.removed {
            let directory = root.join(CONTROL).join("snapshots").join(&snapshot.id);
            require_directory(&directory)?;
        }
        for snapshot in &plan.report.removed {
            let directory = root.join(CONTROL).join("snapshots").join(&snapshot.id);
            io_at(
                fs::remove_dir_all(&directory),
                "remove pruned snapshot",
                &directory,
            )?;
        }
        report = Some(plan.report);
        Ok(())
    })();
    combine(result, lock.release())?;
    print_prune(&report.expect("successful pruning creates a report"), json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::snapshots::{
        create,
        tests::{count, setup},
    };

    #[test]
    fn prune_keeps_newest_snapshots_and_explicitly_protected_history() {
        let (_temp, vault, saves) = setup("snapshot-prune");
        for value in ["one", "two", "three", "four"] {
            fs::write(saves.join("save.dat"), value).unwrap();
            create(&vault, &saves, Some(value.into()), false).unwrap();
        }
        let snapshots = history(&vault).unwrap();
        let protected = snapshots[3].id.clone();
        let expected_removed = snapshots[2].id.clone();
        let newest = [snapshots[0].id.clone(), snapshots[1].id.clone()];

        let plan = prune_plan(
            &vault,
            &snapshots,
            2,
            None,
            std::slice::from_ref(&protected),
            true,
        )
        .unwrap();
        assert_eq!(plan.report.removed.len(), 1);
        assert_eq!(plan.report.removed[0].id, expected_removed);
        assert_eq!(plan.report.retained, 3);

        prune(
            &vault,
            2,
            None,
            std::slice::from_ref(&protected),
            false,
            false,
        )
        .unwrap();
        assert_eq!(count(&vault, "snapshots"), 3);
        assert!(
            vault
                .join(CONTROL)
                .join("snapshots")
                .join(protected)
                .exists()
        );
        for id in newest {
            assert!(vault.join(CONTROL).join("snapshots").join(id).exists());
        }
        assert!(
            !vault
                .join(CONTROL)
                .join("snapshots")
                .join(expected_removed)
                .exists()
        );
    }

    #[test]
    fn prune_age_removes_only_old_snapshots_beyond_recent_and_protected_retention() {
        let (_temp, vault, saves) = setup("snapshot-prune-age");
        for value in ["oldest", "recent", "newest"] {
            fs::write(saves.join("save.dat"), value).unwrap();
            create(&vault, &saves, Some(value.into()), false).unwrap();
        }
        let mut snapshots = history(&vault).unwrap();
        let protected = snapshots[1].id.clone();
        snapshots[1].manifest.created_at = Utc::now() - chrono::Duration::days(10);
        let plan = prune_plan(&vault, &snapshots, 1, Some(5), &[protected], true).unwrap();
        assert_eq!(plan.report.removed.len(), 0);
        let plan = prune_plan(&vault, &snapshots, 1, Some(5), &[], true).unwrap();
        assert_eq!(plan.report.removed.len(), 1);
        assert_eq!(plan.report.removed[0].id, snapshots[1].id);
    }

    #[test]
    fn prune_dry_run_does_not_delete_snapshots() {
        let (_temp, vault, saves) = setup("snapshot-prune-dry-run");
        for value in ["one", "two", "three"] {
            fs::write(saves.join("save.dat"), value).unwrap();
            create(&vault, &saves, None, false).unwrap();
        }
        let before = history(&vault).unwrap();

        prune(&vault, 1, None, &[], true, false).unwrap();

        assert_eq!(history(&vault).unwrap().len(), before.len());
    }

    #[test]
    fn prune_rejects_invalid_or_unknown_protection_requests() {
        let (_temp, vault, saves) = setup("snapshot-prune-validation");
        fs::write(saves.join("save.dat"), b"save").unwrap();
        create(&vault, &saves, None, false).unwrap();

        assert!(prune(&vault, 0, None, &[], true, false).is_err());
        assert!(prune(&vault, 1, None, &["invalid".into()], true, false).is_err());
        assert!(prune(&vault, 1, None, &["a".repeat(64)], true, false).is_err());
    }
}
