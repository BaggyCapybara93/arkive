# Working on Arkive

Arkive is a Rust 2024 CLI for file operations, archives, and game-save vaults.
Preserving user data is the first priority.

## Start here

- Check `git status --short --branch` and read the
  [latest handoff](.agent/PROGRESS.md) before continuing earlier work.
  Verify the handoff against the current code and preserve unrelated edits.
- Use [README.md](README.md) and the relevant [command guide](docs/README.md)
  to understand expected behavior. Check the [backlog](.agent/IDEAS.md)
  when planning work. The user's request defines the task.

## Where to work

- `src/main.rs` starts the CLI. `src/cli/mod.rs` merges settings and dispatches
  commands. Keep arguments and handlers together in the relevant `src/cli/`
  module. Use flattened command groups to preserve top-level syntax.
  Check `src/batch_module/` when changing an operation available in batch jobs.
- `src/file_module/` implements file and archive operations. Reuse the staging
  and no-overwrite helpers in `src/file_module/ops.rs` and the path and hash
  checks in `src/file_validation/`.
- `src/metadata_module/` owns the metadata index, shards, and recovery.
- `src/vault/` owns vault initialization and locking. Profiles and snapshots
  each have a directory with a `mod.rs` entry point and focused submodules.
  `src/remote/` handles transport and the separate remote file area.

## Preserve behavior

- Keep `--dry-run` free of persistent changes. Check for path overlap,
  symlinks, and destination collisions before modifying files.
- Preserve locking, verification, and cleanup on failure. Keep published
  snapshots immutable and restore only into a new destination. A shared
  profile must still match the source approved on the local host.
- Keep existing CLI flags, JSON output, and on-disk formats compatible unless
  the task calls for a change. Update the relevant guide when behavior changes.

## Verify changes

Use `crate::test::TestDir` for isolated filesystem tests. Cover failure paths
and dry runs when changing operations that write or delete data. Run focused
tests first, for example `cargo test --locked vault::profiles`. For Rust changes,
run the following checks before handoff and report any you could not run.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
```

For documentation-only changes, check affected links, paths, and examples.
Use `git diff --check` and review new files separately.

## Leave a handoff

- After substantive work, replace the entry in [.agent/PROGRESS.md](.agent/PROGRESS.md)
  with a short summary of the latest task. Use **Changes**, **Verification**,
  and **Remaining work**. Carry forward unresolved blockers that still matter.
  When pausing mid-task, give the next concrete step.
- Keep [.agent/IDEAS.md](.agent/IDEAS.md) for open proposals. Remove completed items and
  narrow partially completed ones to the remaining work.
- Keep lasting project guidance here. Use Git history for older changes.
