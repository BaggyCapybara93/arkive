# Arkive Ideas

Open ideas for Arkive. For the latest work and verification, see
[PROGRESS.md](PROGRESS.md).

## Local game-save cloud

Build Arkive into a local-first, Steam Cloud-like save system backed by a
filesystem vault.

### Next milestones

- Support multiple save paths in a single game profile.
- Add a command to pull snapshots from a remote vault.
- Recover interrupted network operations and clean up abandoned staging files.
- Detect conflicts from a shared base snapshot and preserve both versions for
  binary save files instead of overwriting either one.

### Later ideas

- Add per-profile schedules and richer time-based retention policies.
- Integrate with the platform trash/recycle-bin API, while retaining Arkive's
  portable trash as a fallback where no native integration is available.
- Add a standalone `verify` command for archives.
- Store portable metadata under an XDG data directory.
- Support authenticated peer-to-peer repositories.
- Game discovery for Steam, Proton, Heroic, Lutris, and emulators.

## Encryption and accounts

- Add optional hybrid post-quantum recipient encryption for standalone files
  and archives, including key generation and recovery across versions.
- Review the standalone encryption format and test recovery independently
  before recommending it for irreplaceable backups.
- Use envelope encryption with a random vault key.
- Support password unlock using an Argon2id-derived key.
- Support passkey unlock where WebAuthn PRF is available; keep password and
  recovery-key fallbacks because passkey PRF support is platform-dependent.
- Store separate wrapped vault-key slots for passwords, passkeys, devices, and
  recovery keys so credentials can be added, changed, or revoked cheaply.
- Generate an offline recovery key during vault creation and make recovery
  failure explicit before trusting a new vault.
- Encrypt snapshot manifests as well as save contents.
- Use keyed object IDs so encrypted content-addressed storage does not expose
  plaintext SHA-256 equality between users or vaults.
- Add account namespaces for separate users or game accounts, such as Steam
  account A versus Steam account B.
- Add per-account read-only/read-write permissions, device pairing, revocation,
  audit history, and storage quotas.
- Protect vault data with encryption independently of SMB/NFS share permissions.

## Metadata persistence and recovery

- Support metadata recovery when shard files are corrupt.
- Make metadata writes durable across power loss.

## Physical media archiving

- Support writing backups directly to external disks, removable media, and
  tape devices through a media-backend abstraction.
- Initialize new archive media with an Arkive media ID, human-readable label,
  vault identity, and format metadata.
- Inspect media before writing and refuse to continue when its identity does
  not match the expected media ID.
- Enforce safe writes so a backup cannot overwrite the wrong disk, drive, or
  tape merely because it was mounted at the expected path.
- Hash and verify files or archive blocks after writing to physical media.
- Record media write history, capacity, verification results, and incomplete
  writes so interrupted archive jobs can be resumed or diagnosed.
- Automatically write files or snapshots tagged as high priority to selected
  archive media when an explicit command or policy trigger runs.

## Organization and tagging

- Add file tags and priority levels that can be used by backup and archive
  policies.
- Extend `organize` to sort by filename patterns or tags.

## Event-driven automation

- Add non-cron automation for file changes, completed snapshots, mounted media,
  device arrival, and game start or exit events.
- Debounce repeated filesystem events and retain a periodic reconciliation
  fallback for missed watcher notifications.
- Support explicit automation policies with destination, priority, scanning,
  failure behavior, and pre/post command hooks.

## Multi-target replication and server mode

- Support configuring multiple backup destinations and replicating one vault
  to all selected locations.
- Track per-destination state, partial failures, retry history, and the last
  verified snapshot available at each location.
- Add device registration and revocation, leases, and audit history to shared
  server repositories.
- Make replication resumable and verify each destination independently before
  marking a backup complete.

## Malware scanning

- Add optional ClamAV scanning before backup, after backup, or both.
- Support configurable warning versus failure behavior when ClamAV is missing,
  reports an infection, or cannot scan a file.
- Avoid rescanning identical content-addressed objects unnecessarily while
  retaining scan results and timestamps in backup metadata.

## Additional game-save ideas

- Detect running games and refuse or delay snapshots while save files are being
  written.
- Support pre-sync and post-sync hooks for games that need a clean shutdown or
  cache flush.
- Extend `status` and `diff` to show which files changed on each machine and
  report conflicts.
- Add per-game retention policies that protect milestones such as “before
  starting New Game Plus.”
- Add save validation and optional game-specific sanity checks.
- Support portable path variables for Windows, macOS, Linux, Proton prefixes,
  and emulator directories.
- Add vault export/import and offline recovery workflows.
- Add repairable audit logs and workflows for repairing vault damage.

## User experience

- Add a terminal UI for browsing games, snapshots, conflicts, and vault health.
- Show desktop notifications when sync succeeds, fails, or needs conflict
  resolution.
- Add `arkive game status --all` for a compact overview of every configured
  game and its sync state.
- Support portable encrypted exports for moving saves between machines.
- Make restoring to a test directory easy to discover in the TUI and CLI help.
- Show clear explanations for unavailable mounts, unsupported filesystems,
  and unresolved conflicts.

## Archive improvements

- Add compression heuristics for tar archives containing already-compressed
  files such as JPEG, PNG, MP4, WebM, and ZIP.
- Report compression choices and resulting sizes for ZIP and tar archives.
