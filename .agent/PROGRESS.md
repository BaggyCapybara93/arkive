# Latest agent handoff

## Compression levels

### Changes

- Added per-command `--level` and batch `compression_level` for tar, standalone
  streams, ZIP and 7z. Validation uses the resolved codec. Defaults are unchanged.
- Added liblz4 for explicit LZ4 levels. Zstandard levels 20–22 run single-threaded
  to limit memory use. Documented the CLI and batch options.

### Verification

All 230 tests, formatting, Clippy with warnings denied and whitespace checks
passed. Read CLI output with gzip, bzip2, xz, zstd, lz4, Python zipfile and
macOS bsdtar. Confirmed an invalid dry run left no output.

### Remaining work

Add named presets in a separate commit. Windows and Linux interoperability
remain untested.
