#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
app=io.github.devatlas.DevAtlas.Sandbox
arch=$(flatpak --default-arch)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT HUP INT TERM
mkdir -p "$stage/files" dist
packaging/stage-flatpak.sh "$stage/files"
cat > "$stage/metadata" <<MANIFEST
[Application]
name=$app
runtime=org.gnome.Platform/$arch/50
sdk=org.gnome.Sdk/$arch/50
command=devatlas-desktop
MANIFEST
flatpak build-finish --share=ipc --socket=wayland --socket=fallback-x11 \
    --talk-name=io.github.devatlas.DevAtlas.Host "$stage"
flatpak build-export "$stage/repo" "$stage" stable
flatpak build-bundle "$stage/repo" "dist/$app.flatpak" "$app" stable
