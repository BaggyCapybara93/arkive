# Latest agent handoff

## Standalone compression

### Changes

- Added direct compression and extraction for `.gz`, `.zst`, `.lz4`, `.xz`,
  and `.bz2`. CLI and batch jobs infer the codec from standalone suffixes.
  Compound tar suffixes retain their existing behavior.
- Added metadata-backed deployment and documented the [file commands](../docs/file-operations.md)
  and [batch settings](../docs/batch-and-configuration.md).
- The preceding 7z integration is committed separately as `08ea82a`.

### Verification

All 226 tests, formatting, Clippy with warnings denied, and whitespace checks
passed locally. Tested both directions with gzip, zstd, lz4, xz, bzip2 and
macOS bsdtar (7z). Verified concatenated streams, truncation handling, dry runs,
deployment and a mixed batch.

### Remaining work

Standalone changes are ready for review. Restores have an 8 GiB expanded
file limit. Encrypted 7z archives are unsupported. Windows and Linux
interoperability remain untested.
