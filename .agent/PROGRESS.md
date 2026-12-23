# Latest agent handoff

## Password encryption with RustCrypto

### Changes

- Replaced the uncommitted age prototype with standalone password-based
  `encrypt` and `decrypt` commands. The [Arkive v1 format](../docs/file-operations.md#arkive-encryption-format-v1)
  uses Argon2id and XChaCha20-Poly1305 via RustCrypto STREAM BE32.
- Kept prompting, key derivation, streaming and file staging in `src/encryption/`.
  Removed key generation and deferred post-quantum support to [IDEAS.md](IDEAS.md).
  Earlier .age files need an age-compatible tool.

### Verification

All 241 tests passed on macOS, along with formatting, Clippy with warnings
denied and whitespace checks. Tested interactive password confirmation,
wrong passwords and a tar.zst round trip. Tests cover an independent libsodium
record fixture, stream boundaries, corruption, collisions and dry runs.

### Remaining work

The new file format needs independent review and recovery testing before use
as the sole copy of critical data. Windows and Linux remain untested.
