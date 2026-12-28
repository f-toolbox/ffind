# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versions use
[Semantic Versioning](https://semver.org/).

## [0.7.0] - 2026-12-28

### Added

- `--stream` emits matches as they are discovered instead of collecting them
  for sorting. It overrides the implicit score sort of `-z/--fuzzy`, so fuzzy
  searches stream output immediately; conflicts with `--sort`, `--tree`, and
  `--exec-batch`.

### Changed

- Faster traversal on NTFS, FUSE, and other latency-bound filesystems:
  - directory entries are read into a reusable per-worker buffer before
    matching;
  - `.gitignore` presence is detected from directory listings instead of
    issuing an extra `stat` per directory;
  - metadata queries for matched entries use `statx`/`fstatat` relative to the
    open directory descriptor;
  - path construction for non-matching files is deferred until a match or
    directory descent needs it;
  - `O_NOATIME` fallback is remembered per worker, and unknown entry types are
    resolved through a stack buffer.

## [0.6.1] - 2026-12-20

### Added

- Filesystem compatibility hardening for NTFS (`ntfs3` and `ntfs-3g`/FUSE),
  exFAT, VFAT, XFS, and other Linux filesystems:
  - `statx` failures fall back to `fstatat`; both syscalls retry on `EINTR`.
  - Directory opens retry without `O_NOATIME` on `EPERM`, `EINVAL`,
    `EOPNOTSUPP`, and `ENOSYS`; `getdents64` retries on `EINTR`.
  - Symlink cycle detection handles filesystems reporting inode `0` by
    comparing canonical paths instead of false-matching every directory.
  - Smart ignores now skip NTFS metadata directories (`$RECYCLE.BIN`,
    `System Volume Information`, `$Extend`) and `lost+found`; use
    `--no-smart-ignore` to include them.
- `scripts/fs-matrix.sh` now also exercises NTFS3, `ntfs-3g`, exFAT, VFAT, and
  XFS — nested traversal, case-insensitive extensions, JSON metadata, hashing,
  line counts, empty/size/owner filters, `--files-from`, `-l`, and
  symlink-cycle following where supported.

## [0.6.0] - 2026-12-20

### Added

- `--files-from <PATH>` reads search roots from a file or stdin (`-`). Input is
  newline-separated by default, or NUL-separated when it contains NUL bytes so
  root names with newlines are preserved; blank entries are skipped. Conflicts
  with an explicit positional `PATH` and `--tree`.
- Unit and integration coverage for newline/CRLF/NUL root lists, stdin lists,
  mixed file and directory roots, empty lists, absolute paths, `--max-depth 0`,
  missing list files, and flag conflicts.

## [0.5.4] - 2026-12-19

### Added

- `cargo binstall` metadata for prebuilt GNU and musl x86_64 Linux archives.
- Unified `SHA256SUMS` release manifest; release builds now use `--locked`
  and verify every per-archive checksum before uploading.

## [0.5.3] - 2026-12-19

### Added

- Shared byte-size and time/date parsing through `ftool-common` 0.1.0.
- Property tests for JSON streaming of arbitrary path bytes and nested/mutual
  symlink-cycle traversal coverage.
- CI coverage reporting (`cargo-llvm-cov`), `cargo-machete`, and `cargo-deny`
  checks.

### Changed

- Refreshed dependency requirements to current stable releases and upgraded
  `sha2` to 0.11.3.

## [0.5.2] - 2026-12-16

### Changed

- Updated dependencies and repository metadata for the `f-toolbox`
  organization. Refresh the yanked `serde` family to 1.0.230.

## [0.5.1] - 2026-12-16

### Added

- A `ffind(1)` man page (`docs/ffind.1`), installed by the AUR package and
  shipped in release tarballs.

## [0.5.0] - 2026-12-16

### Added

- `-p`/`--full-path` matches the pattern against the printed path instead of
  the base name, while extensions and type filters still use the entry name.
- `--ignore-file <PATH>` adds gitignore-syntax rules from a file (repeatable);
  explicit ignore files are still honored with `--no-ignore`.
- `--hash-algo <crc32|sha256>` selects the hash used by `--hash`. SHA-256
  emits a 64-character hex `sha256` field instead of `crc32`.
- `-t`/`--type` now accepts multiple types, either repeated (`-t f -t l`) or
  comma-separated (`-t f,l`).

### Fixed

- Patterns containing `/` are no longer reinterpreted as the search root when
  an explicit path is supplied, so `ffind -p "src/main" .` works as expected.

## [0.4.0] - 2026-12-07

### Added

- `--no-smart-ignore` disables the built-in ignore list (`node_modules`,
  `target`, `.cargo`, …) while still honoring `.gitignore` files.
- `--exec-batch` splits very large result sets into several invocations instead
  of failing with `E2BIG` when the argument block exceeds `ARG_MAX`.
- A compile-time assertion pins the `linux_dirent64` `d_name` offset used by the
  raw `getdents64` reader, so an ABI layout change fails the build instead of
  corrupting names at runtime.

### Changed

- **(breaking)** `--size` now matches regular files only; directories and
  symlinks no longer satisfy the filter with their inode or link-string size.
- `--sort name` and `--sort score` no longer query `statx` for every match.
  `--tree` now does, so executable files are colored correctly.

### Fixed

- Streaming output no longer deadlocks when stdout is closed or `--limit` is
  reached while more than the channel capacity (4096) of matches is queued.
- Empty filter values are rejected instead of silently changing the result:
  `-E ""` no longer excludes every entry and `--owner ","` is an error.
- `--reverse` without `--sort` (or `-z`) and `--min-depth` greater than
  `--max-depth` are rejected with a clear error instead of doing nothing.
- `-l/--long` and `--json` are mutually exclusive instead of silently letting
  JSON win.
- Directories that disappear between listing and opening (`ENOENT`,
  `ENOTDIR`) are skipped as a normal race instead of aborting the walk.
- `--exclude` matches raw name bytes without a per-entry `String` allocation,
  so patterns are compared byte-for-byte instead of against replacement
  characters produced by lossy UTF-8 conversion.
- `--tree` no longer prints a trailing slash for a file start point, and shows
  unnamed start points (`/`, `..`) verbatim instead of collapsing them to `.`.
- A closed stdout (`ffind ... | head`) is treated as a normal early exit for
  `--tree`, `--json`, and `--generate-completions` instead of reporting a
  broken pipe or panicking.
- `--exec-batch` now expands `{/}`, `{//}`, and `{/.}` in addition to `{}`.
- `-l/--long` renders the setuid, setgid, and sticky bits (`s`, `S`, `t`, `T`).
- Virtual filesystems are skipped when the current directory is `/`, matching
  the explicit `/` start point.
- `--empty` no longer reports entries whose metadata could not be read.
- Reading a file that was interrupted by a signal is retried instead of being
  treated as unreadable (`--hash`, `--lines`, `--contains`).
- Archive names are highlighted regardless of extension case.
- `-X/--exec` and `--exec-batch` preserve non-UTF-8 path bytes in placeholders
  and appended arguments instead of passing a replacement-character path.
- `--tree` keeps distinct non-UTF-8 names as separate entries and preserves
  their original bytes.
- Absolute date filters reject negative hours and minutes instead of letting
  `mktime` normalize them into a different timestamp.
- `--case-sensitive` now applies to fuzzy matching, and conflicting matching
  modes (`-x`, `-g`, `-r`, `-z`) are rejected instead of silently prioritized.
- Case-insensitive name and content matching no longer conflates invalid UTF-8
  bytes with a literal replacement character, and ASCII needles use Unicode
  case folding when file contents contain non-ASCII text.
- `--contains` supports needles larger than the 64 KiB read buffer and keeps
  Unicode matches intact across chunk boundaries.
- Dangling symlinks under `-L/--follow` report their link size, mtime, and mode
  instead of fabricated zero metadata.
- Directory open and traversal failures are reported with a nonzero exit status
  instead of silently returning partial results.
- `--newer-than` and `--older-than` exclude entries exactly equal to the cutoff,
  and absolute dates before the Unix epoch are accepted.

## [0.3.0] - 2026-11-18

### Fixed

- `-X/--exec` no longer swallows command failures: a missing binary or a
  non-zero exit status now reports an error and exits non-zero.
- Write errors in collector mode (`--sort`, `--tree`, `--exec-batch`) now abort
  the run instead of silently truncating output (for example on a full disk).
- `--json` no longer aborts on non-UTF-8 file names; invalid bytes are replaced
  with `U+FFFD` in the `path` field.
- `--summary` now counts matches executed through `-X/--exec`.
- `-j 0` and thread counts above 1024 are rejected with a clear error.
- Unnamed start points (`.`, `..`, `/`) are matched and printed, so
  `ffind . -m 0` behaves like `find . -maxdepth 0`.
- `--exclude` now works on non-UTF-8 names.

### Changed

- **(breaking)** A bare positional word is always the pattern now. Use `.`,
  `..`, `/`, or a path containing `/` to select a different search root;
  previously an existing directory name was silently treated as the root.
- **(breaking)** `-X/--exec` and `--exec-batch` now reject output flags that
  cannot apply (`--json`, `-l`, `-0`, `--lines`) instead of ignoring them.
- Symlink cycle detection uses a persistent ancestor chain, so extending it is
  O(1) per directory instead of cloning a hash set.
- Idle workers back off with short sleeps instead of spinning at full CPU while
  another worker is busy with a slow entry (`--hash`, `--lines`).
- With `--sort`, `-X/--exec` now runs after sorting.
- **(breaking)** MSRV raised to Rust 1.88 (let-chains and the current `globset`
  release) and verified in CI.

### Documentation

- Corrected the `LS_COLORS` claim and the pinned release version.
- Documented that `-z/--fuzzy` implies score sorting and therefore collects all
  matches in memory.
- Added `scripts/bench.sh` to reproduce the README benchmarks.

## [0.2.1] - 2026-11-16

### Added

- `--owner` filter by user name or numeric UID, with owner data in JSON output.
- AUR packaging for `ffind-rs` and `ffind-rs-bin`.

### Fixed

- Unicode case-insensitive matching for non-ASCII names.
- Idempotent release asset uploads when a tag is re-pushed.

## [0.2.0] - 2026-11-15

### Added

- `--hash` (CRC32), `--newer-than`/`--older-than`, and `--tree`.
- `--lines` counting with `--sort lines` and a total in `--summary`.

### Changed

- Renamed the crate to `ffind-rs` for crates.io; the binary stays `ffind`.
