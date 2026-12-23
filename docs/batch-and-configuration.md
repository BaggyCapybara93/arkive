# Batch files and configuration

## Batch operations

```text
arkive batch <FILE>
arkive batch <FILE> --plan
```

Batch files may contain an object with an `operations` array or a top-level
array. Supported `work_type` values are `move`, `copy`, `compress`, and
`rename`.

```json
{
  "operations": [
    {
      "work_type": "move",
      "source": "file1.txt",
      "destination": "backup/"
    },
    {
      "work_type": "copy",
      "source": "myproject/",
      "destination": "backup/myproject/",
      "recursive": true,
      "timestamp": false
    },
    {
      "work_type": "compress",
      "source": "data/",
      "destination": "backup/data.tar.xz",
      "compression_method": "xz",
      "compression_level": 4
    },
    {
      "work_type": "compress",
      "source": "portable-saves/",
      "destination": "backup/portable-saves.zip",
      "archive_format": "zip"
    },
    {
      "work_type": "compress",
      "source": "server.log",
      "destination": "backup/server.log.zst",
      "archive_format": "standalone",
      "compression_preset": "fast"
    }
  ]
}
```

Operations may use `source`, `destination`, `recursive`, `timestamp`,
`compression_method`, `compression_level`, `compression_preset`, `archive_format`,
and `cleanup`.

- A destination ending in `.gz`, `.zst`, `.lz4`, `.xz`, or `.bz2` selects
  standalone compression for a single regular file. You can also specify
  `"archive_format": "standalone"`. The suffix sets the codec and any explicit
  `compression_method` must match.
- Compound suffixes such as `.tar.zst` keep the default tar behavior. The
  configured compression method applies unless the job sets `compression_method`.
- Set `archive_format` to `zip` or `7z` for those containers. Omit
  `compression_method` for both.
- A `compress` job can specify an integer `compression_level` (alias `level`)
  or a `compression_preset` (alias `preset`) of `fast`, `balanced`, or `best`.
  Arkive checks [levels and presets](file-operations.md#compression-levels-and-presets)
  before execution, including during `--plan`. It rejects jobs that specify
  both options or use either option on another operation.

`cleanup` is an optional object that runs only the named cleanup actions after
its job succeeds. A bare `true` is intentionally not accepted: emptying the
trash, deduplicating, and removing empty directories must be explicit. `path`
is required for `deduplicate`, `scan_unused`, and `scan_empty_dirs`; it is not
needed for `empty_trash` alone.

```json
{
  "work_type": "copy",
  "source": "screenshots/",
  "destination": "backup/screenshots/",
  "recursive": true,
  "cleanup": {
    "path": "backup/screenshots/",
    "scan_empty_dirs": true
  }
}
```

Batch jobs share the available CPU budget for Zstandard compression. Arkive
allocates workers based on the batch pool size and uses single-threaded
compression when there is insufficient capacity.
With at least three batch workers, Arkive can give up to four spare CPU
threads to one Zstandard input of at least 16 MiB when all other Zstandard
inputs are files of at most 1 MiB. Directories, unknown sizes and balanced
workloads keep the even allocation. Jobs stay in submission order.

Batch jobs may run in parallel, so avoid operations that modify overlapping
paths. If a job fails, other queued jobs may still finish. The command exits
with an error identifying the lowest-numbered failed job and its cause.

Before submitting jobs, Arkive validates the batch and prints a preflight plan
with resolved source paths, destination base paths, and cleanup actions. A
timestamped destination's exact name is chosen at run time. The plan flags
overlapping paths because those jobs wait on path locks and their execution
order is not guaranteed.
Use `--plan` to inspect this information without running jobs or creating a
configuration file. The plan does not scan file contents or guarantee that
paths will remain unchanged before execution.

```bash
arkive batch batch.json
arkive batch batch.json --plan
```

## Configuration

On first non-configuration command, Arkive creates `config.json` beside the
executable. Inspect and update it through the CLI:

```bash
arkive config path
arkive config show
arkive config get compression-method
arkive config set compression-method zstd
arkive config set enable-trash false
arkive --dry-run config set enable-trash false
```

Boolean values must be `true` or `false`. The supported keys are
`enable-trash`, `verbose`, `dry-run`, `recursive`, `enable-metadata`,
`compression-method`, and `use-timestamp`.
`--dry-run` previews a `config set` change without writing it.

The configuration includes settings such as:

```json
{
  "enable_trash": true,
  "verbose": false,
  "dry_run": false,
  "recursive": false,
  "enable_metadata": false,
  "compression_method": "gzip",
  "use_timestamp": false,
  "created_at": 1787616000,
  "updated_at": 1787616000
}
```

The timestamp fields are Unix timestamps and are managed automatically. Global
CLI flags can override selected behavior for one run. Portable backup metadata
is separate from this runtime configuration.

## Metadata index recovery

If the metadata index becomes corrupt or loses entries after an interrupted
update, run `arkive --dry-run metadata-rebuild` to inspect the number of entries
that can be recovered, then run `arkive metadata-rebuild` to replace the index.
The command reads the shards stored next to the running Arkive executable and
does not require the original files to still exist. It refuses to replace the
index if a shard is corrupt, misplaced, or contains duplicate paths. Repair or
recover those shards first. If the index is missing while the shard directory
contains entries, metadata operations fail until the index is rebuilt instead
of treating the store as empty. Updates also leave a transaction marker until
the shard and index have both been written. If a process is interrupted or an
update fails, subsequent metadata operations report the marker and require a
rebuild. Intact shards are authoritative, so a shard change completed before
the interruption is kept. A dry-run rebuild leaves the marker in place, and a
failed rebuild never clears it.

Metadata operations and rebuilds coordinate
through a persistent `.metadata.lock` file in the core directory. The lock is
released when a process exits; do not delete or replace the file while Arkive
is running. This coordinates only Arkive versions that support the lock, so
stop older versions before operating on the same metadata. The filesystem must
support advisory file locking.

For metadata created by an older version, run `arkive metadata-init-lock` once
before a metadata dry run. This creates only the coordination file and its parent
directory. A dry run never initializes it.

Rebuild ignores abandoned temporary files rather than restoring or deleting
them. Once recovery is complete, use `arkive --dry-run metadata-cleanup` to
list recognizable temporary index and shard files, then `arkive metadata-cleanup`
to remove them. Only regular files matching Arkive's generated names are
selected; other files and symlinks are left alone. The command refuses to run
while a transaction marker remains, the index cannot be read, or a metadata
directory is a symlink. If removal fails partway through, the error lists files
already removed. Review the preview before removing files, and stop older
Arkive versions and other programs modifying the metadata directory first.

The marker detects interrupted processes; it does not guarantee recovery after
power loss or filesystem failure.
