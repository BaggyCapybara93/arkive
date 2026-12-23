# Latest agent handoff

## Compression levels and presets

### Changes

- Added numeric levels in `96503b9`, then added `--preset fast|balanced|best`
  and the matching `--fast`, `--balanced` and `--best` shortcuts.
- CLI and batch jobs share [codec-specific levels](../docs/file-operations.md#compression-levels-and-presets).
  Batch jobs accept `compression_level` or `compression_preset`. Conflicting
  options fail before execution. Omitting both keeps the existing defaults.

### Verification

All 234 tests, formatting, Clippy with warnings denied and whitespace checks
passed. Verified external decoding of all seven formats on macOS, checked
bzip2 headers for each preset through the CLI and batch runner, and checked
dry runs, batch plans, conflicting options and the JSON documentation examples.

### Remaining work

Windows and Linux interoperability remain untested. High compression levels
can use substantial memory per job, especially in concurrent batches.
