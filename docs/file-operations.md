# File operations and backups

Arkive's general file commands use explicit destinations and transactional
staging where practical. Use `--dry-run` before destructive operations.

## Move

```text
arkive move [--recursive] <SRC> <DEST>
```

Move a file or directory. Directories require `--recursive`; recursive moves
copy the tree first and then remove the source. If ignore rules exclude part
of a recursive move, only successfully copied items are removed from the
source. A non-recursive move fails if its destination already exists, including
when moving a file into a directory that already contains that filename.

```bash
arkive move file1.txt backup/
arkive move --recursive myproject/ backup/myproject/
arkive --dry-run move --recursive myproject/ backup/myproject/
```

## Copy

```text
arkive copy [--recursive] <SRC> <DEST>
```

Copy a file or directory. Directories require `--recursive`. Regular file
copies are verified by comparing source and destination SHA-256 hashes.
Recursive copies reject included symbolic links within the source or symbolic
links in an existing destination directory, leaving the destination unchanged
on failure.

```bash
arkive copy file1.txt backup/
arkive copy --recursive myproject/ backup/myproject/
arkive copy --recursive myproject/ backup/myproject/ --metadata
```

## Compress

```text
arkive compress [--format <FORMAT>] [--method <METHOD>] [--level <N> | --preset <PRESET>] <SRC> <DEST>
```

### Compression levels and presets

Use `--level` for an exact level or select a preset with `--preset fast`,
`--preset balanced`, or `--preset best`. The shortcuts `--fast`, `--balanced`,
and `--best` work the same way. Choose only one option per command.
Omitting all of them keeps the existing defaults.

Presets keep the selected codec and adjust its level. Lower levels favor
speed. Higher levels can save space at the cost of extra time and memory.
These values apply to both archives and single files.

| Codec | Levels | Default | Fast | Balanced | Best |
| --- | --- | --- | --- | --- | --- |
| gzip, bzip2, XZ, ZIP (Deflate) | 1–9 | 6 | 1 | 6 | 9 |
| 7z (LZMA2) | 1–9 | 3 | 1 | 3 | 9 |
| Zstandard | 1–22 | 3 | 1 | 3 | 22 |
| LZ4 | 1–12 | `lz4_flex` default | 1 | 6 | 12 |

```bash
arkive compress --level 1 server.log server.log.gz
arkive compress --method zstd --level 12 data/ backup/data.tar.zst
arkive compress --format 7z --level 5 saves/ backup/saves.7z
arkive compress --fast server.log server.log.lz4
arkive compress --method zstd --preset balanced data/ backup/data.tar.zst
arkive compress --format zip --best data/ backup/data.zip
```

Arkive checks the range even during a dry run. ZIP levels affect only Deflate
entries. LZ4 levels and presets use liblz4 and produce standard LZ4 frames.
Zstandard levels 20–22 run single-threaded to limit memory use. Allow extra
memory for high levels, especially when running several jobs at once.

### Single files

For a single regular file, choose a destination ending in `.gz` (gzip),
`.zst` (Zstandard), `.lz4`, `.xz`, or `.bz2` (bzip2). Arkive writes a standard
compressed stream containing just the file's bytes. The suffix selects the codec
even when the configured default differs. An explicit `--method` must match.
Use `--format standalone` to require this mode. Compound extensions such as
`.tar.gz` are reserved for archives.

```bash
arkive compress server.log server.log.zst
arkive extract server.log.zst restored.log
arkive compress --format standalone database.sql database.sql.gz --metadata
arkive deploy database.sql.gz --destination restored.sql
```

Standalone compression keeps the original, refuses existing destinations, and
rejects directories and symbolic links. Arkive can restore up to 8 GiB of
expanded data per standalone file, including all concatenated frames.

### Archives

Create a tar archive compressed with gzip, Zstandard, LZ4, XZ, or bzip2. Accepted
methods are `gzip`/`gz`, `zstd`/`zst`, `lz4`, `xz`, and `bzip2`/`bz2`. The destination
extension must match the selected method: `.tar.gz`/`.tgz` for gzip,
`.tar.zst`/`.tzst` for Zstandard, `.tar.lz4` for LZ4, `.tar.xz` for XZ, or
`.tar.bz2`/`.tbz`/`.tbz2` for bzip2.
Zstandard automatically uses up to four background compression workers when
CPU capacity permits. LZ4 favors quick archive creation and restoration; XZ favors smaller archives
at the cost of more CPU time. bzip2 is a widely supported compatibility format,
but is generally slower than LZ4 or Zstandard.

Use `--format zip` to create a Deflate-compressed `.zip` archive instead. ZIP is
a separate container format, so it cannot be combined with `--method`. ZIP
creation accepts regular files and directories, but rejects symbolic links to
avoid portability surprises. Known pre-compressed formats such as JPEG, PNG,
MP4, WebM, ZIP, and PDF are stored directly inside ZIP archives; other files use
Deflate. Tar compression remains stream-wide and therefore applies to every
entry.

Use `--format 7z` with a `.7z` destination for LZMA2 compression. Arkive
groups up to 16 files into a solid block so related files can share a
dictionary. It starts a new block when the group would exceed 64 MiB.
Larger files get their own block. ZIP and 7z both support ignore rules and
`--metadata`, reject symlinks, and select their own codec. Omit `--method`.

```bash
arkive compress data/ backup/data.tar.gz
arkive compress --method zstd data/ backup/data.tar.zst
arkive compress --method lz4 data/ backup/data.tar.lz4
arkive compress --method xz data/ backup/data.tar.xz
arkive compress --method bzip2 data/ backup/data.tar.bz2
arkive compress --format zip data/ backup/data.zip
arkive compress --format 7z saves/ backup/saves.7z --metadata
arkive compress data/ backup/data.tar.zst --metadata
```

Timestamped destination names are controlled by the `use_timestamp`
configuration setting. There is no separate `--timestamp` option.

## Standalone encryption

Use `encrypt` on a single regular file or an existing archive. For a directory,
create the archive first. Decryption restores the original bytes. Extract the
restored archive separately.

```bash
arkive encrypt notes.txt notes.txt.arkenc
arkive decrypt notes.txt.arkenc restored.txt

arkive compress --method zstd saves/ saves.tar.zst
arkive encrypt saves.tar.zst saves.tar.zst.arkenc
arkive decrypt saves.tar.zst.arkenc recovered.tar.zst
arkive extract recovered.tar.zst restored-saves/
```

Arkive prompts in a terminal with input hidden and asks for confirmation when
encrypting. Use a long, unique password and keep it in a password manager.
There is no password reset. Test a restore and keep an independent backup.
The Arkive format is new and has not undergone independent security review.

### Storage and recovery

- Use a new destination in an existing, trusted directory. Arkive keeps the
  source, including any plaintext archive. The output filename, approximate
  size and separate `.arkive.json` sidecars remain visible.
- Arkive stages output in the destination directory and publishes decrypted
  files only after authentication succeeds. An interrupted process can leave
  temporary plaintext behind. On Unix, new files are owner-only.
- `arkive --dry-run encrypt notes.txt notes.txt.arkenc` checks paths without
  prompting or writing. Decryption previews inspect the header without
  authenticating the contents.
- These commands are independent of vault storage and native ZIP or 7z
  passwords. For `.age` files from the earlier prototype, use an age-compatible
  tool with the original password or private key. Renaming a file cannot
  convert it.

### Arkive encryption format v1

The recommended extension is `.arkenc`. The 43-byte header starts with ASCII
`ARKENC`, followed by bytes `00 01` (hex), a random 16-byte salt and a random
19-byte stream nonce. The password is encoded as UTF-8 without normalization.
Argon2id v1.3 derives a 32-byte key with 65,536 KiB of memory, three passes
and four lanes. These costs are fixed for v1.

The payload uses RustCrypto STREAM BE32 with XChaCha20-Poly1305. Each record
authenticates the entire header as associated data. The nonce suffix is a
four-byte big-endian counter starting at zero and a one-byte final flag
(0 or 1). Each full record contains 256 KiB of ciphertext and a 16-byte tag.
A mandatory final record contains less than 256 KiB and its own tag. Empty
files and exact multiples of 256 KiB end with a tag over empty plaintext.

## Extract

```text
arkive extract <ARCHIVE_OR_STREAM> <DESTINATION>
```

For standalone streams, supply a new output filename. Arkive ignores embedded
filenames and publishes the file only after decoding succeeds. For archives,
supply a new directory. Neither operation requires a metadata sidecar.

Arkive recognizes `.tar`,
`.tar.gz`/`.tgz`, `.tar.zst`/`.tzst`, `.tar.lz4`, `.tar.xz`,
`.tar.bz2`/`.tbz`/`.tbz2`, `.zip`, and `.7z` by filename. The destination must not
exist; it is created as a directory containing the archive's top-level entries.
GNU sparse tar entries are extracted as regular files. Holes are written as
zeroes and count toward both per-file and total expanded-size limits.
Extraction stages the contents before publication and refuses links, special
files, duplicate entry paths, unsafe paths, and existing destinations. The
limits described below for compressed deployment also apply to extraction;
tar streams may have at most 1 MiB of decoded trailing data after the end marker,
and Zstandard extraction limits the decoder window to 256 MiB.
`--dry-run` checks the filename and paths but does not inspect archive contents.

```bash
arkive --dry-run extract saves.tar.zst ./extracted-saves
arkive extract saves.tar.zst ./extracted-saves
arkive extract backup/saves.7z ./unpacked
```

## Portable backup metadata and deploy

Pass `--metadata` to `copy`, `move`, or `compress` to write a portable
`<backup>.arkive.json` sidecar. Keep the sidecar beside the backup when moving
it to another machine.

```bash
arkive compress saves saves.tar.zst --method zstd --metadata
arkive deploy saves.tar.zst --destination ./restored-saves
```

Deploy requires an explicit destination by default because the sidecar is
untrusted input. To use the recorded original path, opt in explicitly:

```bash
arkive deploy saves.tar.zst --use-recorded-destination
```

Existing destinations are refused unless `--force` is supplied. Deployment
leaves the backup intact. Compressed backups are extracted according to their
recorded archive format and compression metadata. To contain decompression bombs
and malformed archives, compressed deployment accepts at most 100,000 entries,
8 GiB per file, 16 GiB total expanded data, 4 KiB paths, and 128 path
components. An archive exceeding a limit is rejected before it is published to
the destination. XZ deployment additionally caps decoder memory at 256 MiB.
Tar deployment rejects symbolic link entries.
ZIP deployment only accepts unencrypted Stored or Deflate entries and rejects
unsafe paths, symbolic links, duplicate paths, and overlapping entries.

7z extraction and deployment support unencrypted solid and non-solid archives
with common codecs including LZMA, LZMA2, Copy, Deflate, and bzip2. The 7z
reader uses a 256 MiB memory limit for header parsing and decoder dictionaries.
Encrypted entries, deletion markers, and links are rejected.
