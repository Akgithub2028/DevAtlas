# DevAtlas

DevAtlas searches approved Linux workspaces through a local daemon, CLI, and GTK4/libadwaita desktop app. The daemon indexes filenames, source, PDFs, notebooks, screenshots, timed media, and Git history. Optional CPU packs add semantic retrieval and speech transcription.

**DevAtlas Community 0.4.0** supports offline search, artifact provenance, private captures, storage review, and approved workspace restoration. All Community tools run without an account. Optional SSH search connects only to hosts and roots you enroll. This release provides an Ubuntu 24.04 x86-64 Debian package, an x86-64 AppImage, and a sandboxed Flatpak search frontend for the native daemon. Installation and recovery procedures are below.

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

## Multimodal search

```bash
devatlas search 'symbol:benchmark_inference'
devatlas search 'key:precision'
devatlas search 'kind:git correct fp16'
devatlas search --hybrid 'why did half precision inference fail'
devatlas search --semantic 'kind:image screenshot of a terminal error'
devatlas search --image-example /approved/workspace/screenshot.png 'kind:video'
devatlas preview HIT_ID
devatlas analyze-media HIT_ID --start-ms 63000 --end-ms 69000
```

Result JSON includes source lines, config keys, notebook cells, PDF pages, OCR boxes, media intervals, or Git OIDs when available. `import:` shows resolved, ambiguous, and unresolved static imports. Notebook output text requires `roots add --notebook-outputs`. Git history accepts `--workspace` and `--root`. For a linked worktree, approve its common metadata directory with `roots git-metadata ROOT_ID /absolute/path/to/.git`. Pass `off` to revoke the metadata grant. Use `repo:` for a worktree path relative to its root, and `roots git-history ROOT_ID LIMIT` to request deeper bounded history. For an approved source file, `devatlas lsp-import SOURCE DOCUMENT_SYMBOLS_JSON` accepts a `DocumentSymbol[]` response from a trusted LSP client. It validates the UTF-16 positions against the source revision. Go modules resolve across approved roots in the same workspace.

### CPU packs

`devatlas models list` prints exact revisions, required files, SHA-256 checksums, and storage sizes. Obtain the files from the listed URLs, preserve each pack's paths, and import them with `devatlas models import PACK DIRECTORY`. Import verifies the pinned artifacts and publishes them atomically. Search can run offline after installation. The Community daemon opens no TCP listener.

MiniLM and CLIP use the ONNX Runtime CPU provider. Install the Python runtime packages into `${XDG_DATA_HOME:-$HOME/.local/share}/devatlas/cpu-runtime` or set `DEVATLAS_ONNX_RUNTIME` to an absolute directory containing them. The tested Python 3.12 stack uses ONNX Runtime 1.27.0, tokenizers 0.22.2, NumPy 1.26.4, and Pillow 10.2. `devatlas models probe minilm 'check the text encoder'` checks that the local runtime can load the pack. Whisper requires a CPU build of `whisper-cli` v1.8.2. Place it at `/usr/lib/devatlas/whisper-cli` or set `DEVATLAS_WHISPER_CLI` to its absolute path. OCR uses Tesseract English data from the installed OCR pack or the host Tesseract installation.

PDF and FFmpeg extraction, OCR, Git, and the CPU workers use Landlock ABI 3 or newer and seccomp. They receive bounded inputs and have a zero-byte writable scratch budget. Extraction runs below the filesystem indexing loop. Media enrichment starts with the first 60 seconds. Use `analyze-media` to queue a later interval. The JSON from `devatlas hit HIT_ID` lists analyzed time ranges and their subtitle, ASR, or gap coverage. `devatlas enrichment pause` and `resume` control background work. Battery policy pauses enrichment by default while discharging. `battery-on` opts in, and `battery-auto` restores automatic behavior.

### Desktop packages

| Artifact | Host requirements and activation |
| --- | --- |
| Debian | Ubuntu 24.04, GTK4 and libadwaita via GJS, plus the optional decoders above. Launch DevAtlas or run `devatlas open-search`. `python3-nautilus` enables the Nautilus context actions. |
| AppImage | The same host GTK and decoder stack. Run `--register` from the AppImage's permanent path to register its user service, launcher, GNOME provider, and Nautilus extension. `--unregister` removes those entries. Use `--daemon` and `--cli` for headless operation. `APPIMAGE_EXTRACT_AND_RUN=1` supports a FUSE-free launch. |
| Flatpak | GNOME Platform 50 and a matching native host package installed. The UI talks to the host bridge through its named session-bus service. Host file previews and workspace approval open in the native app. |

GNOME Overview includes a folder only after you enable it in DevAtlas settings or run `devatlas roots shell ROOT_ID on`. The provider exposes filenames without indexed snippets. Use Ctrl+K inside the app. If the GlobalShortcuts portal is unavailable, configure your desktop's custom shortcut to run `devatlas open-search`.

On GNOME 46, Overview looks for provider descriptors in the session's `XDG_DATA_DIRS`. For an AppImage registration, include `${XDG_DATA_HOME:-$HOME/.local/share}/devatlas-desktop` in that list when starting GNOME and preserve its existing system directories. This directory contains only the Overview descriptor. The Debian package installs its descriptor in `/usr/share`.

The package builders are `packaging/build-deb.sh`, `packaging/build-appimage.sh`, and `packaging/build-flatpak.sh`. The AppImage builder expects `APPIMAGETOOL` and `APPIMAGE_RUNTIME`. Set `DEVATLAS_FLATPAK_OUTPUT` when building a versioned bundle. The Debian and AppImage packages include the locked dependency and license inventory. The Flatpak frontend uses the host bridge for search and forwards native settings to the host app. Uninstalling the application preserves its local catalog. To delete the catalog, model packs, and settings, stop the daemon and run `devatlas data delete --yes`. Catalog upgrades retain approved roots. Older binaries refuse to open a newer schema.

## Community workspace tools

Record a run in an enrolled root with project-relative input and output paths. DevAtlas preserves the program's terminal I/O unless capture is explicitly enabled. Capture relays stdout and stderr through pipes, so some programs may display output differently. Command arguments and environment values stay out of run records. A recorded file version is identified by a BLAKE3 digest and filesystem revision.

```bash
devatlas run --root ROOT_ID --input config.toml --output result.txt -- ./build-result
devatlas runs ROOT_ID
devatlas lineage ROOT_ID result.txt
devatlas lineage export ROOT_ID result.txt > evidence.json
devatlas lineage import ROOT_ID < evidence.json
```

Cooperating commands can opt in with `--artifacts on` and call `devatlas artifact register output result.txt` once the output is complete. The shipped Python helper supports `--artifacts notebook` with a saved notebook digest, cell ID and a fresh execution ID. "What produced this?" opens the same evidence from a GTK result or Nautilus. Generic before-and-after changes appear as candidates. A matching cooperative registration appears as an observation.

### Private timeline and capture

Use the workspace timeline in the native app or `devatlas timeline ROOT_ID`. The timeline combines indexed file changes, Git history, runs and workspace records. Terminal capture is opt-in through `devatlas run --root ROOT_ID --capture terminal -- PROGRAM`. Output may contain input echoed by the program. Capture filters credential-bearing lines, protected paths and terminal control sequences. Use `devatlas capture pause RUN_ID`, `resume` or `stop` to control a live recording.

The vault uses SQLCipher 4 with FTS5 and a key in the desktop's Secret Service. Ubuntu's stock SQLCipher build may lack FTS5. To bundle the helper in the Debian package, download the [pinned SQLCipher source archive](https://codeload.github.com/sqlcipher/sqlcipher/tar.gz/refs/tags/v4.5.6), install the OpenSSL development headers and Tcl, and run `packaging/build-vault.sh /path/to/sqlcipher-4.5.6.tar.gz` before building the package. The helper build verifies the archive digest. Use `libsecret-tools` with a running Secret Service. Vault access is explicit and automatically prunes payloads older than seven days.

```bash
devatlas vault unlock
devatlas capture import-screenshot ROOT_ID /absolute/path/to/screenshot.png
devatlas vault search ROOT_ID 'CUDA OUT OF MEMORY'
devatlas vault hit ROOT_ID CAPTURE_ID
devatlas vault lock
devatlas vault purge ROOT_ID --yes
```

On Wayland, **Capture window** requests one user-selected window and lets you review one frame before saving it. This requires the XDG ScreenCast portal, GStreamer and PipeWire. Enter excluded application IDs, one per line, in `$XDG_CONFIG_HOME/devatlas/screen-excluded-apps` or the corresponding default config directory. If the portal cannot verify the application's identity against a configured exclusion, explicit screenshot import remains available. [ScreenCast portal contract](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html)

### Workspace reconstruction and storage

```bash
devatlas workspace capture ROOT_ID 'Incident workspace'
devatlas workspace attach-editor SNAPSHOT_ID < editor-layout.json
devatlas workspace attach-tmux SNAPSHOT_ID SESSION_NAME
devatlas workspace attach-compose SNAPSHOT_ID compose.json PROJECT SERVICE
devatlas restore plan SNAPSHOT_ID --fresh recovery [--editor] [--tmux] [--compose]
devatlas restore apply PLAN_ID --approve PLAN_HASH
devatlas restore apply PLAN_ID --approve PLAN_HASH --approve-services
devatlas restore services-ready PLAN_ID
```

Each attach command returns a new snapshot ID. The VS Code bridge in `adapters/vscode` exports supported tabs, groups and available selections and reopens them in an already trusted, single-folder workspace. The restore launcher can also open selected files and their cursors in a fresh editor window. Restored tmux sessions run fresh Bash panes. Use the plan ID's first 16 characters in `tmux -S "$XDG_RUNTIME_DIR/devatlas/tmux-PREFIX" attach -t devatlas`. Compose accepts bounded JSON files with local images, service names, profiles and dependency lists. Review the resolved image IDs and dependency closure before approving services. Services start in an isolated network mode using the approved local images.

The native Storage Review dialog shows exact groups and candidates. Use `devatlas storage plan ROOT_ID keeper.txt duplicate.txt` to review a specific move. Apply and restore use the reviewed plan hash. Files move into recoverable same-filesystem Trash and still use disk space until Trash is emptied.

### Read-only MCP

Create a grant with an enrolled root ID, expiry in minutes and maximum excerpt bytes. Add `--lineage` to allow bounded provenance metadata. Revoke the grant with `devatlas mcp grant revoke GRANT_ID`.

```bash
devatlas mcp grant create ROOT_ID 60 1024 --lineage
claude mcp add --scope local --transport stdio devatlas -- /usr/bin/devatlas mcp serve --grant GRANT_ID
```

For Codex, add the following entry to your configuration. Forward any custom XDG paths used by the daemon. Each client retains the operating-system permissions of any separately configured shell.

```toml
[mcp_servers.devatlas]
command = "/usr/bin/devatlas"
args = ["mcp", "serve", "--grant", "GRANT_ID"]
env_vars = ["XDG_RUNTIME_DIR", "XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"]
```

The stdio endpoint exposes scoped search, hit lookup, symbol listing and optional lineage metadata under MCP 2025-11-25. [MCP stdio contract](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports) · [Codex MCP setup](https://developers.openai.com/codex/mcp) · [Claude Code MCP setup](https://code.claude.com/docs/en/mcp)

### Backup selection preview

Use **Settings → Workspace backup → Preview backup scope** to choose saved snapshot metadata and any individual files you want to include. The preview shows the selected objects and their sizes. The CLI accepts the local root, a logical root ID for device mapping, and explicit selections.

```sh
devatlas backup preview ROOT_ID LOGICAL_ROOT_ID --snapshot SNAPSHOT_ID --file src/main.rs
```

The initial selection is empty. Snapshot selection includes relative locations and workspace metadata. File contents enter a selection only through `--file` or the file chooser. The preview runs locally and returns a digest that changes if a selected version changes.

After pairing devices, use `devatlas backup seal ROOT LOGICAL_ROOT COLLECTION SNAPSHOT --approve DIGEST` to write the approved snapshot as an encrypted envelope. On the receiving device, select its enrolled destination root and pass the envelope on standard input to `devatlas backup recover ROOT LOGICAL_ROOT COLLECTION`. The command verifies the signed version, checks the recovery quota, and returns the imported snapshot ID for `devatlas restore plan SNAPSHOT_ID`. Preview and approve the normal restore plan before applying it. Git restores require the saved commit in the destination clone.

### Developer Pro account preview

Developer Pro hosted services remain in development. For an explicitly configured test service, use `devatlas account configure ISSUER CLIENT_ID PORT SERVICE SCOPE` with `http://localhost:PORT/oauth/callback` as the registered redirect URI. Native GTK Settings and `devatlas account sign-in` open the system browser. Secret Service stores the refresh token.

Use `devatlas account status`, `devatlas account sign-out`, `devatlas account export`, `devatlas account revoke-device DEVICE_ID`, and `devatlas account delete --yes` for account actions. The export, device revocation, and delete commands require a configured control service. Local workspaces and search are available without an account.

### Pair devices and recover device keys

On each device, run `devatlas sync device init` to create a signing and encryption identity in Secret Service. On the first device, run `devatlas sync membership create` and keep the collection ID. Independently verify the second device's fingerprint and pass its `public` record to `devatlas sync membership enroll COLLECTION FINGERPRINT` on the first device. Pass the resulting signed history to `devatlas sync membership accept FIRST_DEVICE_FINGERPRINT` on the second device after independently verifying that fingerprint.

`devatlas sync membership revoke COLLECTION DEVICE_ID` rotates the collection key and publishes a new signed epoch. An already authorized device retains access to data and keys it previously received. `devatlas sync recovery export FILE` writes an encrypted device-key bundle and prints a one-time recovery key to the terminal. Keep the key and bundle separately. On an empty installation, pass that key on standard input to `devatlas sync recovery import FILE`, then accept the previously trusted signed collection history.

## SSH host enrollment

On the Linux host, run the normal per-user `devatlasd` service, add and index the folder, then run `devatlas-remote share ROOT_ID` under the same user. The SSH session needs the same private `XDG_RUNTIME_DIR` and DevAtlas data directories as the daemon. For a background service use the user service's runtime directory, typically `/run/user/UID`. To enforce a smaller index quota on the host, set `DEVATLAS_INDEX_BYTES` in the daemon's service environment.

On the client, create an OpenSSH host alias with its intended user and identity or agent. Obtain the server public key file and verify its SHA256 fingerprint independently with the host operator. Then enroll the exact root and pin the key.

```sh
devatlas remote enroll research-box ROOT_ID /path/to/ssh_host_ed25519_key.pub SHA256:VERIFIED_FINGERPRINT
devatlas remote list
devatlas remote status research-box
```

`DEVATLAS_SSH_CONFIG` can point to a separate absolute OpenSSH configuration file. The client uses public-key authentication and its private pin while disabling forwarding, multiplexing, and SSH key updates. After independently verifying a rotated host key, revoke and enroll the host again. Use `devatlas remote revoke ALIAS` on the client or `devatlas-remote unshare ROOT_ID` on the host to remove access.

For a dedicated key, the host operator can bind that key to a single shared root using `restrict,command="/usr/bin/devatlas-remote serve --stdio --root ROOT_ID" ssh-ed25519 PUBLIC_KEY` in `authorized_keys`. Arrange the daemon environment through the host account's service or a fixed local wrapper for the forced command.

In native GTK, enable **Search enrolled SSH hosts** from the all-workspaces view. Open a result for a fresh, bounded preview from its enrolled host. Settings displays each host key fingerprint and scope, with a connection check and revocation. In the CLI, use `devatlas search --remote --json -- QUERY`. Each source contributes up to `--limit` hits, with a cap of 20 per SSH host. Pass the returned cursor verbatim with the same query to continue. `devatlas hit RESULT_ID` fetches an excerpt and `devatlas resolve RESULT_ID` returns its scoped locator. Unavailable hosts and unsupported remote modes are reported per source.

## Scope and operating limits

- Root selection rejects symlinked paths, overlapping grants and protected directories. Use `roots remove ROOT_ID` to revoke access immediately and queue index cleanup.
- DevAtlas applies protected credential and cache patterns and Git-style rules in `.gitignore` and `.devatlasignore`. It indexes regular files within the approved root's mount. Missing roots retain stale catalog metadata while result activation verifies the source. Use `roots add --poll` for filesystems with unreliable notifications.
- Filename search covers eligible regular files. DevAtlas indexes at most 192 KiB per readable UTF-8 source, text, log or configuration file. The text payload budget is 72 MB total and 24 MB per root. Status shows root coverage, queued work, disk usage and free space. Revision and stat checks protect excerpts from replaced, deleted or changed files.
- The index pool has a 2.4 GB cap and 2 GB free-space reserve. `DEVATLAS_INDEX_BYTES` lowers the cap to a minimum of 16 MB. `DEVATLAS_POLL_SECONDS` sets the periodic reconciliation interval and `DEVATLAS_MAX_WATCHES` bounds watch count.
- Tokio manages bounded Unix socket IPC and dispatches catalog work to bounded blocking workers. One writer keeps the SQLite WAL catalog and its outbox consistent. Tantivy handles BM25 and trigram retrieval, and BLAKE3 identifies extracted bytes. Upgrading the 0.1.0 package retains the SQLite catalog and approved roots, rebuilds the derived index, and rehashes enrolled text as it is revalidated.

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

Milestone 2 integration tests use generated fixtures and accept a preloaded model directory and runtime. The desktop test uses a private session bus and a display.

```bash
python3 tests/milestone2.py --bin-dir target/release --ocr-pack /staged/packs/ocr
python3 tests/cpu_milestone2.py --bin-dir target/release \
  --packs /staged/packs --runtime /staged/python-runtime --whisper /staged/whisper-cli
dbus-run-session -- python3 tests/desktop_milestone2.py --bin-dir target/release
```
