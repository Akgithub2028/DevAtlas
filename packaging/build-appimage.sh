#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
: "${APPIMAGETOOL:?Set APPIMAGETOOL to an installed appimagetool executable}"
runtime=${APPIMAGE_RUNTIME:?Set APPIMAGE_RUNTIME to the pinned x86_64 AppImage runtime file}
target_dir=${CARGO_TARGET_DIR:-target}
cargo build --release --locked --offline
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT HUP INT TERM
chmod 0755 "$stage"
packaging/stage-native.sh "$stage" "$target_dir"
id=io.github.devatlas.DevAtlas
mv "$stage/usr/share/metainfo/$id.metainfo.xml" "$stage/usr/share/metainfo/$id.appdata.xml"
install -D -m644 README.md "$stage/usr/share/doc/devatlas/README.md"
install -D -m644 packaging/dependencies.md "$stage/usr/share/doc/devatlas/packaging/dependencies.md"
cargo metadata --locked --offline --format-version 1 --filter-platform "$(rustc -vV | sed -n 's/^host: //p')" |
    python3 packaging/licenses.py "$stage/usr/share/doc/devatlas/third-party"
sed 's|Exec=/usr/lib/devatlas/devatlas-desktop|Exec=AppRun|' \
    "desktop/$id.desktop" > "$stage/$id.desktop"
sed -i "s|Icon=system-search|Icon=$id|" "$stage/$id.desktop"
install -D -m644 desktop/devatlas-icon.svg "$stage/$id.svg"
install -D -m644 desktop/devatlas-icon.svg "$stage/.DirIcon"
install -m755 packaging/AppRun "$stage/AppRun"
install -m644 packaging/register-appimage.py "$stage/usr/lib/devatlas/register-appimage.py"
mkdir -p dist
version=$(sed -n 's/^version = "\([^"]*\)"/\1/p' crates/devatlas/Cargo.toml)
ARCH=x86_64 "$APPIMAGETOOL" --runtime-file "$runtime" "$stage" "dist/DevAtlas-${version}-x86_64.AppImage"
