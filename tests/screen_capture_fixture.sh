#!/bin/bash
set -euo pipefail
fixture_dir=$(mktemp -d)
export PIPEWIRE_RUNTIME_DIR="$fixture_dir"
export XDG_RUNTIME_DIR="$fixture_dir"
export XDG_CONFIG_HOME="$fixture_dir/config"
pw= src= wp=
finish() {
    if [ -n "$src" ]; then kill "$src" 2>/dev/null || true; fi
    if [ -n "$wp" ]; then kill "$wp" 2>/dev/null || true; fi
    if [ -n "$pw" ]; then kill "$pw" 2>/dev/null || true; fi
    wait || true
    rm -rf "$fixture_dir"
}
trap finish EXIT
pipewire >"$fixture_dir/pipewire.log" 2>&1 & pw=$!
for i in {1..30}; do
    [ ! -S "$fixture_dir/pipewire-0" ] || break
    sleep .1
done
wireplumber >"$fixture_dir/wireplumber.log" 2>&1 & wp=$!
sleep .3
gst-launch-1.0 -q videotestsrc is-live=true pattern=smpte \
    ! 'video/x-raw,width=320,height=180,format=RGB,framerate=10/1' \
    ! pipewiresink mode=provide 'stream-properties=props,node.name=devatlas-screen-fixture,media.class=Video/Source' \
    >"$fixture_dir/gst.log" 2>&1 & src=$!
node=
for i in {1..20}; do
    node=$(pw-cli ls Node | awk '
        /^[[:space:]]*id [0-9]+,/ { id=$2; sub(/,$/, "", id) }
        /node.name = "devatlas-screen-fixture"/ { print id; exit }
    ')
    [ -z "$node" ] || break
    sleep .15
done
test -n "$node"
echo "Isolated PipeWire fixture node $node"
export DEVATLAS_TEST_PIPEWIRE_NODE="$node"
export DEVATLAS_TEST_PIPEWIRE_SOCKET="$fixture_dir/pipewire-0"
export WAYLAND_DISPLAY=isolated-synthetic
cd "$(dirname "$0")/.."
dbus-run-session -- gjs -m tests/screen_capture_milestone3.mjs
