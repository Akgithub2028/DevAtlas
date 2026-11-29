#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
cargo build --offline --locked --release
target_dir=${CARGO_TARGET_DIR:-target}
arch=$(dpkg --print-architecture)
version=$(sed -n 's/^version = "\([^"]*\)"/\1/p' crates/devatlas/Cargo.toml)
stage=$(mktemp -d)
chmod 0755 "$stage"
trap 'rm -rf "$stage"' EXIT HUP INT TERM
packaging/stage-native.sh "$stage" "$target_dir"
install -D -m644 README.md "$stage/usr/share/doc/devatlas/README.md"
install -D -m644 packaging/dependencies.md "$stage/usr/share/doc/devatlas/packaging/dependencies.md"
mkdir -p "$stage/DEBIAN" dist
vault_deps=
if [ -x "$stage/usr/lib/devatlas/sqlcipher" ]; then
    vault_deps=', libssl3t64, zlib1g'
fi
cargo metadata --locked --offline --format-version 1 --filter-platform "$(rustc -vV | sed -n 's/^host: //p')" |
    python3 packaging/licenses.py "$stage/usr/share/doc/devatlas/third-party"
cat > "$stage/DEBIAN/control" <<CONTROL
Package: devatlas
Version: $version
Architecture: $arch
Maintainer: DevAtlas contributors <devatlas@localhost>
Depends: libc6 (>= 2.38), libsqlite3-0 (>= 3.43), libgcc-s1, libstdc++6$vault_deps
Recommends: gjs, gir1.2-gtk-4.0 (>= 4.14), gir1.2-adw-1 (>= 1.5), poppler-utils, ffmpeg, tesseract-ocr, tesseract-ocr-eng
Suggests: python3-nautilus, xdg-desktop-portal, evince, libgtk-4-media-gstreamer, libsecret-tools, libsodium23, tmux, gstreamer1.0-tools, gstreamer1.0-pipewire, gstreamer1.0-plugins-good
Section: utils
Priority: optional
Description: Local multimodal developer workspace search
 Scoped Linux indexing, CPU inference, GTK search and GNOME integration.
CONTROL
dpkg-deb --root-owner-group --build "$stage" "dist/devatlas_${version}_${arch}.deb"
