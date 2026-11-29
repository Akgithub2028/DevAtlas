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
install -D -m755 "$target_dir/release/devatlas" "$stage/usr/bin/devatlas"
install -D -m755 "$target_dir/release/devatlasd" "$stage/usr/bin/devatlasd"
install -D -m644 packaging/devatlas.service "$stage/usr/lib/systemd/user/devatlas.service"
install -D -m644 proto/devatlas/v1/atlas.proto "$stage/usr/share/devatlas/atlas.proto"
install -D -m644 README.md "$stage/usr/share/doc/devatlas/README.md"
install -D -m644 packaging/dependencies.md "$stage/usr/share/doc/devatlas/packaging/dependencies.md"
mkdir -p "$stage/DEBIAN" dist
cargo metadata --locked --offline --format-version 1 --filter-platform "$(rustc -vV | sed -n 's/^host: //p')" |
    python3 packaging/licenses.py "$stage/usr/share/doc/devatlas/third-party"
cat > "$stage/DEBIAN/control" <<CONTROL
Package: devatlas
Version: $version
Architecture: $arch
Maintainer: DevAtlas contributors <devatlas@localhost>
Depends: libc6 (>= 2.38), libsqlite3-0 (>= 3.43), libgcc-s1
Section: utils
Priority: optional
Description: Local developer workspace search daemon and CLI
 Scoped Linux filesystem indexing and exact, regular expression and lexical search.
CONTROL
dpkg-deb --root-owner-group --build "$stage" "dist/devatlas_${version}_${arch}.deb"
