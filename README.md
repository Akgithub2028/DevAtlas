<div align="center">
  <h1><img src="docs/devatlas-wordmark.svg" width="620" alt="DevAtlas"></h1>
  <p><strong>Search and recover your Linux development workspaces.</strong></p>
  <p>A desktop app and CLI for finding code, documents, media, and the work that produced them.<br>Community runs locally without an account.</p>
  <p>
    <a href="https://github.com/Akgithub2028/DevAtlas/releases/latest"><img src="https://img.shields.io/github/v/release/Akgithub2028/DevAtlas?style=flat-square&amp;label=Release&amp;color=0F766E&amp;logo=github&amp;logoColor=white" alt="Latest Community release"></a>
    <a href="rust-toolchain.toml"><img src="https://img.shields.io/badge/Rust-1.100.1-A94713?style=flat-square&amp;logo=rust&amp;logoColor=white" alt="Rust 1.100.1"></a>
    <a href="#install"><img src="https://img.shields.io/badge/Linux-x86--64-235A97?style=flat-square&amp;logo=linux&amp;logoColor=white" alt="Linux x86-64 packages"></a>
    <a href="#desktop-integration"><img src="https://img.shields.io/badge/Desktop-GTK4-65429C?style=flat-square&amp;logo=gnome&amp;logoColor=white" alt="GTK4 desktop"></a>
  </p>
  <p><a href="#install">Install</a> · <a href="#quick-start">Quick start</a> · <a href="#search">Search</a> · <a href="#workspace-tools">Workspace tools</a> · <a href="#developing">Developing</a></p>
</div>

## What is DevAtlas?

DevAtlas is an installable Linux application. The per-user `devatlasd` daemon indexes folders you approve. The `devatlas` CLI and the native GTK4 app search that index and help you trace artifacts, review duplicates, and restore workspace state. The CLI also works on headless machines.

| Use DevAtlas to | What you can do |
| --- | --- |
| Find files and evidence | Search filenames, source, configuration, Git history, notebooks, PDFs, screenshots, audio, and video. Open a result at its line, page, cell, or timestamp when available. |
| Trace a result | Record a run, register its outputs, and inspect the inputs and file versions that led to an artifact. |
| Recover a workspace | Save snapshots and preview an approved restore for Git worktrees, editor tabs, tmux panes, or selected local Compose services. |
| Review storage and activity | Compare duplicates, move reviewed files to Trash, and search opted-in terminal or screenshot captures in an encrypted vault. |
| Extend search | Query approved SSH hosts or grant a local MCP client read-only access to one root. |

Local search and workspace tools work offline. Optional CPU packs add semantic and image search, OCR, and speech transcription. SSH search connects only to enrolled hosts. Developer Pro hosted services are in development.

## Install

Community `v0.4.0` was verified on **Ubuntu 24.04 x86-64**. Start with the Debian package for the native CLI, daemon, and desktop app. [Latest release and checksums](https://github.com/Akgithub2028/DevAtlas/releases/latest)

| Download | Use it for |
| --- | --- |
| [Debian package](https://github.com/Akgithub2028/DevAtlas/releases/download/v0.4.0/devatlas_0.4.0_amd64.deb) | Native desktop or headless use. Includes the CLI, daemon, user service, and desktop integrations. |
| [AppImage](https://github.com/Akgithub2028/DevAtlas/releases/download/v0.4.0/DevAtlas-0.4.0-x86_64.AppImage) | Portable native use with the host GTK and decoder stack. |
| [Flatpak bundle](https://github.com/Akgithub2028/DevAtlas/releases/download/v0.4.0/DevAtlas-Community-0.4.0.flatpak) | Sandboxed search frontend using GNOME Platform 50 and a matching native DevAtlas installation. It uses the native daemon through a restricted session-bus bridge. |

From the download directory, install the Debian package and start the per-user service.

```bash
sudo apt install ./devatlas_0.4.0_amd64.deb
systemctl --user daemon-reload
systemctl --user enable --now devatlas.service
devatlas doctor
```

<details>
<summary>AppImage, Flatpak, and download verification</summary>

From the AppImage's permanent location, make it executable and register the user service, launcher, GNOME search provider, and Nautilus extension.

```bash
chmod +x DevAtlas-0.4.0-x86_64.AppImage
./DevAtlas-0.4.0-x86_64.AppImage --register
./DevAtlas-0.4.0-x86_64.AppImage
```

Use `--cli` or `--daemon` for headless use and `--unregister` to remove the desktop integration. Set `APPIMAGE_EXTRACT_AND_RUN=1` for FUSE-free execution.

With the native daemon and GNOME Platform 50 installed, add the Flatpak frontend.

```bash
flatpak install --user ./DevAtlas-Community-0.4.0.flatpak
flatpak run io.github.devatlas.DevAtlas.Sandbox
```

Save the checksum file beside your downloads and verify the files you selected. [SHA-256 checksums](https://github.com/Akgithub2028/DevAtlas/releases/download/v0.4.0/DevAtlas-Community-0.4.0-SHA256SUMS)

```bash
sha256sum --ignore-missing -c DevAtlas-Community-0.4.0-SHA256SUMS
```

</details>

### Headless container

The Community Docker image provides the CLI and daemon on Linux/amd64. Run it from a project directory readable by UID `10001`. Docker mounts the project read-only and keeps the index in a named volume. [GitHub Packages](https://github.com/Akgithub2028/DevAtlas/pkgs/container/devatlas)

```bash
docker run -d --name devatlas --network none --cap-drop ALL \
  --security-opt no-new-privileges \
  --mount "type=bind,source=$(pwd -P),target=/workspace,readonly" \
  --mount type=volume,source=devatlas-data,target=/data \
  ghcr.io/akgithub2028/devatlas:0.4.0
docker exec devatlas devatlas roots add --workspace demo /workspace
docker exec devatlas devatlas scan --workspace demo --wait
docker exec devatlas devatlas search --workspace demo 'name:readme'
```

## Quick start

**Desktop.** Launch DevAtlas from your app menu or run `devatlas open-search`. Add a project folder in **Settings → Approved folders**. Search for a filename or a line of text. Press **Ctrl+K** to focus search.

**CLI.** From your project directory, approve the folder, wait for the index, and search it.

```bash
devatlas roots add --workspace demo "$(pwd -P)"
devatlas scan --workspace demo --wait
devatlas search --workspace demo 'ext:rs'
devatlas search --workspace demo --literal 'fn main'
devatlas search --workspace demo --json 'kind:code'
```

Use `devatlas status --workspace demo` to see index coverage and queued work. The root list and search output provide the IDs used by the commands below. Run `devatlas --help` for the full command list.

### Desktop integration

- Enable an approved folder in **GNOME Overview** with `devatlas roots shell ROOT_ID on` or in DevAtlas settings. Overview shows filenames. Open the native app for indexed excerpts and detailed actions.
- Install `python3-nautilus` for **Search this workspace** and artifact history in Nautilus. Use `devatlas open-search` for a desktop shortcut if the GlobalShortcuts portal is unavailable.
- On GNOME 46, add `${XDG_DATA_HOME:-$HOME/.local/share}/devatlas-desktop` to the session's `XDG_DATA_DIRS` when using the AppImage provider. Keep the existing system directories. The Debian provider is installed under `/usr/share`.
- Flatpak forwards file activation and workspace settings to the native app.

## Search

| Mode | Example |
| --- | --- |
| Filename and filters | `devatlas search 'name:inference ext:py'` |
| Exact text | `devatlas search --literal 'CUDA:0'` |
| Regular expression | `devatlas search --regex 'fp[0-9]{2}'` |
| Symbols and config | `devatlas search 'symbol:benchmark_inference'` or `devatlas search 'key:precision'` |
| Git history | `devatlas search 'kind:git correct fp16'` |
| Semantic and hybrid | `devatlas search --hybrid 'why did half precision inference fail'` |
| Image similarity | `devatlas search --image-example /path/to/screenshot.png 'kind:video'` |

Use `--root ROOT_ID` or `--workspace NAME` to narrow a local query. A lexical query supports `name:`, `path:`, `ext:`, `kind:`, `project:`, `after:`, and `before:`. Dates accept UTC `YYYY-MM-DD` or Unix seconds. Literal and Rust regex modes are case-sensitive by default. Add `--case fold` for case-insensitive matching.

```bash
devatlas hit HIT_ID
devatlas resolve HIT_ID
devatlas preview HIT_ID
devatlas analyze-media HIT_ID --start-ms 63000 --end-ms 69000
```

`hit` revalidates a result and `resolve` returns its current path and locator. JSON results include locators and a hex representation of Linux path bytes. Pass the returned `--cursor` with the original query for another page. Changes to the index may invalidate a cursor.

<details>
<summary>Code, Git, notebooks, and media</summary>

- Use `import:` to inspect resolved, ambiguous, and unresolved static imports. Go modules resolve across approved roots within one workspace.
- For a linked Git worktree, grant its common metadata directory with `devatlas roots git-metadata ROOT_ID /absolute/path/to/.git`. Pass `off` to revoke access. Use `repo:` with a root-relative worktree path or `devatlas roots git-history ROOT_ID LIMIT` for deeper bounded history.
- Add `--notebook-outputs` when enrolling a root to index notebook output text. Import trusted LSP `DocumentSymbol[]` data with `devatlas lsp-import SOURCE DOCUMENT_SYMBOLS_JSON`. DevAtlas checks UTF-16 positions against the source revision.
- Media analysis starts with the first 60 seconds by default. `analyze-media` queues another interval. The JSON from `hit` reports subtitle, ASR, and gap coverage. Use `devatlas enrichment pause` or `resume` to control background processing. On battery, `battery-on` opts in and `battery-auto` restores automatic behavior.

</details>

### Optional CPU packs

List pack revisions, required files, and checksums. Download the listed files into a staging directory with their relative paths intact. Imports validate their hashes before activation. [Pinned pack manifest](models/packs.json)

```bash
devatlas models list
devatlas models import minilm /path/to/minilm
devatlas models import clip /path/to/clip
devatlas models probe minilm 'check the text encoder'
devatlas search --semantic 'kind:image screenshot of a terminal error'
```

| Capability | Local runtime |
| --- | --- |
| MiniLM and CLIP | ONNX Runtime CPU provider and Python packages in `${XDG_DATA_HOME:-$HOME/.local/share}/devatlas/cpu-runtime` or an absolute `DEVATLAS_ONNX_RUNTIME` directory. The tested Python 3.12 stack used ONNX Runtime 1.27.0, tokenizers 0.22.2, NumPy 1.26.4, and Pillow 10.2. |
| Whisper | CPU build of `whisper-cli` v1.8.2 at `/usr/lib/devatlas/whisper-cli` or an absolute `DEVATLAS_WHISPER_CLI` path. |
| OCR | Tesseract with English data from the OCR pack or the host installation. |

PDF, FFmpeg, OCR, Git, and CPU workers use bounded inputs, seccomp, and Landlock ABI 3 or later. Once installed, the packs run offline.

## Workspace tools

### Trace artifacts

Record a command in an approved root with project-relative input and output paths. Run records track file versions and BLAKE3 digests while excluding command arguments and environment values from the record.

```bash
devatlas run --root ROOT_ID --input config.toml --output result.txt -- ./build-result
devatlas runs ROOT_ID
devatlas lineage ROOT_ID result.txt
devatlas lineage export ROOT_ID result.txt > evidence.json
devatlas lineage import ROOT_ID < evidence.json
```

Use `--artifacts on` and call `devatlas artifact register output result.txt` inside a cooperating run to associate the finished output. Generic file changes appear as candidates. Cooperative registrations appear as observations. The Python helper also supports opted-in notebook runs with a saved notebook digest, a cell ID, and a fresh execution ID. In GTK or Nautilus, use **What produced this?**. [Artifact adapter](adapters/devatlas_artifacts.py)

### Save and restore a workspace

Capture a workspace and review its restore plan before applying changes. For Git, `--fresh recovery` previews a new worktree under the approved root. Apply uses the plan ID and the approval hash printed by the preview.

```bash
devatlas workspace capture ROOT_ID 'Incident workspace'
devatlas restore plan SNAPSHOT_ID --fresh recovery
devatlas restore apply PLAN_ID --approve PLAN_HASH
```

<details>
<summary>Editor, tmux, and Compose state</summary>

Each attach command returns a new snapshot ID. Use that ID for the next attachment or restore plan.

```bash
devatlas workspace attach-editor SNAPSHOT_ID < editor-layout.json
devatlas workspace attach-tmux SNAPSHOT_ID SESSION_NAME
devatlas workspace attach-compose SNAPSHOT_ID compose.json PROJECT SERVICE
devatlas restore plan SNAPSHOT_ID --fresh recovery --editor --tmux --compose
devatlas restore apply PLAN_ID --approve PLAN_HASH --approve-services
devatlas restore services-ready PLAN_ID
```

- The VS Code adapter records supported tabs, groups, and selections in an already trusted, single-folder workspace. [Editor adapter](adapters/vscode/)
- Restored tmux sessions use fresh Bash panes. Attach with `tmux -S "$XDG_RUNTIME_DIR/devatlas/tmux-PREFIX" attach -t devatlas`, where `PREFIX` is the plan ID's first 16 characters.
- Compose accepts bounded JSON definitions with approved local images, services, profiles, and dependencies. Review image IDs and dependencies before authorizing service startup.

</details>

### Review storage and private activity

**Storage.** In the native **Storage Review** dialog, compare exact duplicates and other candidates. Use `devatlas storage plan ROOT_ID keeper.txt duplicate.txt` to review a move. Apply and restore require the plan hash. Recoverable Trash uses disk space until emptied.

**Timeline and capture.** Use `devatlas timeline ROOT_ID` for file, Git, run, and workspace history. Terminal recording starts only with `devatlas run --root ROOT_ID --capture terminal -- PROGRAM`. Capture filters credential-bearing lines and terminal control sequences. Capturing through pipes can change some programs' output, and the program can echo input. Use `devatlas capture pause RUN_ID`, `resume`, or `stop` during recording.

```bash
devatlas vault unlock
devatlas capture import-screenshot ROOT_ID /absolute/path/to/screenshot.png
devatlas vault search ROOT_ID 'CUDA OUT OF MEMORY'
devatlas vault hit ROOT_ID CAPTURE_ID
devatlas vault lock
```

The vault uses SQLCipher 4 with FTS5 and stores its key in Secret Service. Captures expire after seven days. Use `devatlas vault purge ROOT_ID --yes` to clear a root's captures. For a bundle with FTS5, run `packaging/build-vault.sh` with the pinned SQLCipher archive before building the package. The helper verifies the source digest and requires OpenSSL development headers and Tcl. [Pinned SQLCipher source](https://codeload.github.com/sqlcipher/sqlcipher/tar.gz/refs/tags/v4.5.6)

On Wayland, **Capture window** uses the ScreenCast portal, GStreamer, and PipeWire and lets you review a frame before saving it. Put excluded app IDs in `${XDG_CONFIG_HOME:-$HOME/.config}/devatlas/screen-excluded-apps`, one per line. Use screenshot import if the portal cannot verify a window's identity against the exclusions. [ScreenCast portal contract](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html)

### Preview and transfer an encrypted snapshot

**Settings → Workspace backup → Preview backup scope** shows the chosen objects and sizes. The initial selection is empty. Snapshot metadata includes relative paths. You select individual file contents explicitly.

```bash
devatlas backup preview ROOT_ID LOGICAL_ROOT_ID --snapshot SNAPSHOT_ID
devatlas backup seal ROOT_ID LOGICAL_ROOT_ID COLLECTION_ID SNAPSHOT_ID --approve DIGEST > snapshot.devatlas
devatlas backup recover DESTINATION_ROOT_ID LOGICAL_ROOT_ID COLLECTION_ID < snapshot.devatlas
```

Seal after verifying paired device keys. Recovery checks the authenticated version and quota and returns a snapshot ID for the existing restore preview. The destination Git clone must contain the saved commit.

<details>
<summary>Device pairing, key recovery, and account preview</summary>

Run `devatlas sync device init` on both devices to create identities in Secret Service. Create a collection with `devatlas sync membership create` on the first. Verify the second device's fingerprint independently, then pass its public record to `devatlas sync membership enroll COLLECTION_ID FINGERPRINT` on the first. Transfer the signed history to the second and accept it with `devatlas sync membership accept FIRST_DEVICE_FINGERPRINT` after verifying the first fingerprint.

`devatlas sync membership revoke COLLECTION_ID DEVICE_ID` rotates the collection key. A removed member retains any keys and data it already received. Use `devatlas sync recovery export FILE` to write an encrypted key bundle and save the printed recovery key separately. On an empty installation, provide the key on stdin to `devatlas sync recovery import FILE`, then accept the previously trusted history.

For an explicitly configured test service, `devatlas account configure ISSUER CLIENT_ID PORT SERVICE SCOPE` sets up the OIDC account client. Register `http://localhost:PORT/oauth/callback` as the redirect URI. `devatlas account sign-in` opens the system browser and Secret Service stores the refresh token. Use `account status` or `sign-out` to manage the local session. `account export`, `revoke-device`, and `delete --yes` require a configured control service.

</details>

## SSH search

1. On the Linux host, install the native package, start `devatlasd` as the intended user, index the folder, and run `devatlas-remote share ROOT_ID`. The agent needs the same private XDG runtime and data paths as the daemon.
2. On the client, configure an OpenSSH alias and key or agent. Verify the host key's SHA-256 fingerprint independently and obtain the public key file.
3. Enroll the exact root. Enable **Search enrolled SSH hosts** in native GTK, or include `--remote` in a CLI query.

```bash
devatlas remote enroll research-box ROOT_ID /path/to/ssh_host_ed25519_key.pub SHA256:VERIFIED_FINGERPRINT
devatlas remote status research-box
devatlas search --remote --json -- 'inference failed'
```

DevAtlas pins the host key, uses public-key authentication, and disables forwarding, multiplexing, and key updates. Each SSH source returns up to 20 hits. Results report partial coverage when a host or mode is unavailable. Use `devatlas remote list` to inspect enrollments, `devatlas remote revoke ALIAS` to revoke the local grant, or `devatlas-remote unshare ROOT_ID` to stop sharing on the host.

For a dedicated key, bind it in `authorized_keys` with `restrict,command="/usr/bin/devatlas-remote serve --stdio --root ROOT_ID" ssh-ed25519 PUBLIC_KEY`. `DEVATLAS_SSH_CONFIG` accepts an absolute alternate OpenSSH configuration path. If the host key rotates, verify the new fingerprint before replacing the enrollment.

## Read-only MCP

Grant a client access to one approved root. The grant sets a lifetime in minutes and a maximum excerpt size in bytes. `--lineage` permits bounded provenance metadata.

```bash
devatlas mcp grant create ROOT_ID 60 1024 --lineage
claude mcp add --scope local --transport stdio devatlas -- /usr/bin/devatlas mcp serve --grant GRANT_ID
```

For Codex, add this entry to the client configuration using the returned grant ID. Forward any custom XDG paths used by the daemon.

```toml
[mcp_servers.devatlas]
command = "/usr/bin/devatlas"
args = ["mcp", "serve", "--grant", "GRANT_ID"]
env_vars = ["XDG_RUNTIME_DIR", "XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"]
```

The stdio endpoint exposes scoped search, hit resolution, symbols, and optional lineage. Revoke access with `devatlas mcp grant revoke GRANT_ID`. Separately configured shell tools retain their own OS permissions. [MCP transport](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports) · [Codex MCP setup](https://developers.openai.com/codex/mcp) · [Claude Code MCP setup](https://code.claude.com/docs/en/mcp)

## Operating limits

- **Root boundaries.** Approve non-overlapping roots with no symlink components. DevAtlas excludes protected credentials and cache paths, applies `.gitignore` and `.devatlasignore`, and indexes eligible regular files on the approved mount. `devatlas roots remove ROOT_ID` revokes access and queues cleanup.
- **Index budgets.** Text indexing reads at most 192 KiB per eligible UTF-8 file, with text payload caps of 72 MB total and 24 MB per root. The index pool is capped at 2.4 GB with a 2 GB free-space reserve. `DEVATLAS_INDEX_BYTES` can lower the cap to 16 MB.
- **Files that change or disappear.** Result activation rechecks revision and file metadata. Use `roots add --poll` for filesystems with unreliable notifications. `DEVATLAS_POLL_SECONDS` and `DEVATLAS_MAX_WATCHES` control polling frequency and watch count.
- **Local data.** Catalog, cache, state, and sockets use XDG directories. Keep catalog and cache on local filesystems. The daemon listens on a private Unix socket. Upgrades retain approved roots. Older binaries refuse newer catalog schemas. Uninstalling preserves the catalog. Stop the daemon before using `devatlas data delete --yes` to clear its catalog, packs, and settings.

## Developing

### Build from source

The repository pins **Rust 1.100.1**. You also need a C compiler, binutils, Linux UAPI headers, and SQLite 3.43 or later. The headless baseline is Ubuntu 24.04 x86-64 with `openat2`. The native desktop uses GJS, GTK4, and libadwaita. [Build dependencies](packaging/dependencies.md)

```bash
cargo fetch --locked
cargo build --release --locked --offline
target/release/devatlasd --foreground
```

In another terminal, use `target/release/devatlas` with the [quick start](#quick-start). Both terminals need the same XDG environment and a private, existing `XDG_RUNTIME_DIR`. For a source-tree smoke test, enroll `tests/fixtures/incident` and search for `CUDA:0`.

| Directory | Contents |
| --- | --- |
| [`crates/devatlas/`](crates/devatlas/) | Rust CLI, daemon, SQLite WAL catalog, Tantivy search, bounded Tokio Unix IPC, extraction, and Community commands |
| [`desktop/`](desktop/) | GTK frontend, session-bus bridge, GNOME search and Nautilus integration |
| [`models/`](models/) and [`adapters/`](adapters/) | Pinned CPU model manifests and editor or artifact adapters |
| [`packaging/`](packaging/) | Debian, AppImage, Flatpak, and SQLCipher vault builders |
| [`tests/`](tests/) and [`bench/`](bench/) | Integration fixtures, release checks, and benchmarks |

### Run tests

```bash
cargo fmt --all -- --check
cargo clippy --locked --offline --all-targets --all-features -- -D warnings
cargo test --locked --offline --all-features
python3 tests/milestone1.py --bin-dir target/release
python3 bench/run.py --bin-dir target/release --files 100000 --queries 300 --seed 42
```

<details>
<summary>Multimodal, desktop, and recovery checks</summary>

```bash
python3 tests/milestone2.py --bin-dir target/release --ocr-pack /staged/packs/ocr
python3 tests/cpu_milestone2.py --bin-dir target/release \
  --packs /staged/packs --runtime /staged/python-runtime --whisper /staged/whisper-cli
dbus-run-session -- python3 tests/desktop_milestone2.py --bin-dir target/release
cargo build --release --locked --offline --features pipe-tests
python3 tests/milestone1.py --bin-dir target/release --faults
```

The fault suite uses disposable fixtures with kill checkpoints. The systemd, SSHFS, and disk-full harnesses are under `tests/`. SSHFS and disk-full checks use isolated mounts. The desktop test requires a display. Package production binaries with the default features. [Test and release fixtures](tests/)

</details>

### Package and contribute

Use `packaging/build-deb.sh`, `packaging/build-appimage.sh`, or `packaging/build-flatpak.sh`. Set `APPIMAGETOOL` and `APPIMAGE_RUNTIME` for AppImage or `DEVATLAS_FLATPAK_OUTPUT` for a versioned Flatpak bundle. Debian and AppImage include locked third-party notices. [Dependency inventory](packaging/dependencies.md)

For a bug report, include the DevAtlas version, distribution, package type, and a minimal reproduction using synthetic data when possible. For a pull request, summarize the behavior change and the checks you ran. [Issues](https://github.com/Akgithub2028/DevAtlas/issues) · [Pull requests](https://github.com/Akgithub2028/DevAtlas/pulls)

The project-wide license is unspecified. Third-party licenses are listed in the dependency inventory.
