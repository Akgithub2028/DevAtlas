#!/bin/sh
set -eu
stage=$1
target_dir=${2:-target}
install -D -m755 "$target_dir/release/devatlas" "$stage/usr/bin/devatlas"
install -D -m755 "$target_dir/release/devatlasd" "$stage/usr/bin/devatlasd"
install -D -m755 "$target_dir/release/devatlas-remote" "$stage/usr/bin/devatlas-remote"
if [ -x "$target_dir/release/sqlcipher" ]; then
    install -D -m755 "$target_dir/release/sqlcipher" "$stage/usr/lib/devatlas/sqlcipher"
    install -D -m644 "$target_dir/release/sqlcipher.LICENSE" "$stage/usr/share/doc/devatlas/SQLCipher.LICENSE"
fi
install -D -m644 packaging/devatlas.service "$stage/usr/lib/systemd/user/devatlas.service"
install -D -m644 proto/devatlas/v1/atlas.proto "$stage/usr/share/devatlas/atlas.proto"
for file in adapters/vscode/*; do
    install -D -m644 "$file" "$stage/usr/share/devatlas/adapters/vscode/${file##*/}"
done
install -D -m644 adapters/devatlas_artifacts.py "$stage/usr/share/devatlas/adapters/devatlas_artifacts.py"
install -D -m644 models/packs.json "$stage/usr/share/devatlas/model-packs.json"
for file in desktop/devatlas-desktop desktop/devatlas-session-service; do
    install -D -m755 "$file" "$stage/usr/lib/devatlas/${file##*/}"
done
for file in desktop/*.mjs; do
    install -D -m644 "$file" "$stage/usr/lib/devatlas/${file##*/}"
done
for file in desktop/*.service; do
    install -D -m644 "$file" "$stage/usr/share/dbus-1/services/${file##*/}"
done
for file in desktop/*.desktop; do
    install -D -m644 "$file" "$stage/usr/share/applications/${file##*/}"
done
for file in desktop/*.ini; do
    install -D -m644 "$file" "$stage/usr/share/gnome-shell/search-providers/${file##*/}"
done
for file in desktop/*.metainfo.xml; do
    install -D -m644 "$file" "$stage/usr/share/metainfo/${file##*/}"
done
install -D -m644 desktop/devatlas-icon.svg "$stage/usr/share/icons/hicolor/scalable/apps/io.github.devatlas.DevAtlas.svg"
install -D -m644 desktop/nautilus/devatlas.py "$stage/usr/share/nautilus-python/extensions/devatlas.py"
