#!/bin/sh
set -eu
appdir=$1
id=io.github.devatlas.DevAtlas
sandbox_id=$id.Sandbox
install -D -m755 desktop/devatlas-desktop "$appdir/bin/devatlas-desktop"
install -m644 desktop/app.mjs desktop/client.mjs desktop/shortcuts.mjs desktop/media.mjs desktop/screen-capture.mjs "$appdir/bin/"
install -D -m644 "desktop/$id.desktop" "$appdir/share/applications/$sandbox_id.desktop"
sed -i -e 's|Exec=/usr/lib/devatlas/devatlas-desktop|Exec=devatlas-desktop|' \
    -e "s|Icon=$id|Icon=$sandbox_id|" "$appdir/share/applications/$sandbox_id.desktop"
install -D -m644 "desktop/$id.metainfo.xml" "$appdir/share/metainfo/$sandbox_id.metainfo.xml"
sed -i -e "s|$id</id>|$sandbox_id</id>|" -e "s|$id.desktop|$sandbox_id.desktop|" \
    "$appdir/share/metainfo/$sandbox_id.metainfo.xml"
install -D -m644 desktop/devatlas-icon.svg "$appdir/share/icons/hicolor/scalable/apps/$sandbox_id.svg"
