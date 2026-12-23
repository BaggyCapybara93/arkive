# Latest agent handoff

## 7z archive support

### Changes

Added LZMA2 7z creation to the CLI and batch jobs, plus bounded extraction
and metadata-backed deployment. ZIP and 7z share filtering and traversal.
See the [file operations guide](../docs/file-operations.md).

### Verification

All 221 tests, formatting, Clippy with warnings denied, and whitespace checks
passed locally. Arkive and macOS `bsdtar` extracted each other's archives.
Also checked single-file deployment, empty directories and dry runs.

### Remaining work

Standalone compression is next. 7z encryption is unsupported. Windows and
Linux interoperability remain untested.
