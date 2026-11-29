# DevAtlas

DevAtlas indexes approved Linux directories and provides local filename, lexical, literal and regex search. The daemon runs as your user, serves a Unix socket, monitors local roots with inotify, and reconciles cached results against the filesystem.

## Build and run

The headless baseline is Ubuntu 24.04 on x86-64 with a Linux kernel supporting openat2. Use the Rust 1.100.1 toolchain pinned in the repository, a C compiler and binutils, libc and Linux UAPI headers, and SQLite 3.43 or later. The locked Cargo dependencies can be fetched once and built offline. [Dependency inventory](packaging/dependencies.md)

```bash
cargo fetch --locked
cargo build --locked --offline --release
target/release/devatlasd --foreground
```

In another terminal, run these commands from the workspace root.

```bash
target/release/devatlas doctor
target/release/devatlas roots add --workspace incident ./tests/fixtures/incident
target/release/devatlas scan --workspace incident --wait
target/release/devatlas search --workspace incident --literal 'CUDA:0'
target/release/devatlas search --workspace incident --regex 'fp(16|32)'
target/release/devatlas search --json 'project:incident kind:code "inference failed"'
```

Use `name:` for a folded filename, `path:` for a relative file or prefix, and `ext:`, `kind:`, `project:`, `after:` and `before:` to narrow lexical queries. Dates accept UTC `YYYY-MM-DD` or Unix seconds. Literal and regex modes search indexed text with case-sensitive matching by default. Regex uses Rust regex syntax with bounded pattern compilation. Use `--case fold` for case-insensitive literal or regex. `--root` and `--workspace` scope any query mode. Use the cursor with the same request to continue paging. A changed search generation can invalidate it. JSON paths include a hex representation of the original Linux bytes. Use `hit` to revalidate a result and `resolve` for its current path and anchor.

`packaging/build-deb.sh` produces a Debian package under `dist/`. After installing it, run `systemctl --user daemon-reload` and `systemctl --user enable --now devatlas.service`. `devatlas daemon start` starts the installed user service on demand. Keep catalog and cache on local filesystems and set `XDG_RUNTIME_DIR` to an existing private directory for a headless session. Catalog, state, cache, and socket use their respective XDG locations.

## Scope and operating limits

- Root selection rejects symlinked paths, overlapping grants and protected directories. Use `roots remove ROOT_ID` to revoke access immediately and queue index cleanup.
- DevAtlas applies protected credential and cache patterns and Git-style rules in `.gitignore` and `.devatlasignore`. It indexes regular files within the approved root's mount. Missing roots retain stale catalog metadata while result activation verifies the source. Use `roots add --poll` for filesystems with unreliable notifications.
- Filename search covers eligible regular files. DevAtlas indexes at most 192 KiB per readable UTF-8 source, text, log or configuration file. The text payload budget is 72 MB total and 24 MB per root. Status shows root coverage, queued work, disk usage and free space. Revision and stat checks protect excerpts from replaced, deleted or changed files.
- The index pool has a 2.4 GB cap and 2 GB free-space reserve. `DEVATLAS_INDEX_BYTES` lowers the cap to a minimum of 16 MB. `DEVATLAS_POLL_SECONDS` sets the periodic reconciliation interval and `DEVATLAS_MAX_WATCHES` bounds watch count.
- Tokio manages bounded Unix socket IPC and dispatches catalog work to bounded blocking workers. One writer keeps the SQLite WAL catalog and its outbox consistent. Tantivy handles BM25 and trigram retrieval, and BLAKE3 identifies extracted bytes. Upgrading the 0.1.0 package retains the SQLite catalog and approved roots, rebuilds the derived index, and rehashes enrolled text as it is revalidated. [Plan and verification status](checklist.md)

## Verify

```bash
cargo test --offline --locked
cargo build --offline --locked --release
python3 tests/milestone1.py --bin-dir target/release
python3 bench/run.py --bin-dir target/release --files 1000000
```

The tests create temporary directories, launch the normal socket transport and operate on a synthetic corpus. The fault binary adds kill checkpoints and the isolated-volume fixture controls.

```bash
cargo build --offline --locked --release --features pipe-tests
python3 tests/milestone1.py --bin-dir target/release --faults
```

The checks for the extracted Debian service, SSHFS polling/unmount and kernel disk-full recovery are in `tests/systemd_milestone1.py`, `tests/mount_milestone1.py` and `tests/disk_full_milestone1.py`. The mount tests use disposable files and unprivileged FUSE. The package includes only the standard production build.
