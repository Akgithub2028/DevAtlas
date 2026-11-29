# DevAtlas dependency inventory

The Cargo lockfile fixes exact versions. The Debian build generates a resolved Linux license inventory and copies notices from the local Cargo cache into the package's documentation directory.

| Direct dependency | Role | License reference |
| --- | --- | --- |
| Rust 1.100.1 and Cargo | Pinned compiler and build tooling | [Rust license](https://github.com/rust-lang/rust/blob/master/COPYRIGHT) |
| C toolchain, Linux UAPI headers, and glibc | Build and platform shim for descriptor-relative I/O and socket credentials | Distro package copyright files |
| SQLite 3.43+ | WAL catalog, revision and extraction records, projection outbox | [SQLite copyright](https://sqlite.org/copyright.html) |
| Tantivy 0.27.0 | On-disk BM25, exact terms and trigrams, atomic metadata publication, segment compaction | [Tantivy license](https://github.com/quickwit-oss/tantivy/blob/main/LICENSE) |
| Tokio 1.54.1 | Asynchronous Unix socket IPC and bounded blocking dispatch | [Tokio license](https://github.com/tokio-rs/tokio/blob/master/tokio/LICENSE) |
| regex 1.13.2 | Bounded UTF-8 regex on indexed text | [Rust regex licenses](https://github.com/rust-lang/regex) |
| BLAKE3 1.8.8 | Content and cursor digests | [BLAKE3 licenses](https://github.com/BLAKE3-team/BLAKE3) |
| systemd | User service lifecycle and resource controls | [systemd licenses](https://github.com/systemd/systemd/tree/main/LICENSES) |

Ubuntu's native packages supply their license notices in `/usr/share/doc`. The package dependencies are glibc, libgcc and SQLite. Fetch the Cargo dependencies with `cargo fetch --locked` before the first offline package build. Packaging the notices also requires Python 3.

| Milestone 2 dependency | Role | License reference |
| --- | --- | --- |
| Tree-sitter and its pinned language grammars | Static source parsing and locators | [Tree-sitter license](https://github.com/tree-sitter/tree-sitter/blob/master/LICENSE) |
| gix | Read-only Git objects and refs in an isolated process | [Gitoxide licenses](https://github.com/GitoxideLabs/gitoxide) |
| serde and serde_json | Bounded notebook, manifest, and worker payload parsing | [Serde licenses](https://github.com/serde-rs/serde) |
| SHA-2 and USearch | Model checksum verification and vector projections | [RustCrypto licenses](https://github.com/RustCrypto/hashes), [USearch license](https://github.com/unum-cloud/usearch/blob/main/LICENSE) |
| Poppler, FFmpeg, Tesseract, GJS, GTK4, libadwaita, and Nautilus Python | Optional host extraction and desktop components | Distro package copyright files |
| ONNX Runtime, tokenizers, NumPy, Pillow, and whisper.cpp | Optional CPU runtime | [ONNX Runtime license](https://github.com/microsoft/onnxruntime/blob/main/LICENSE), [Tokenizers license](https://github.com/huggingface/tokenizers/blob/main/LICENSE), [NumPy license](https://numpy.org/doc/stable/license.html), [Pillow license](https://github.com/python-pillow/Pillow/blob/main/LICENSE), [whisper.cpp license](https://github.com/ggml-org/whisper.cpp/blob/master/LICENSE) |
| Model weights, tokenizers, preprocessing, and OCR trained data | Optional artifacts supplied by the operator | [Pinned pack manifest](../models/packs.json) |
