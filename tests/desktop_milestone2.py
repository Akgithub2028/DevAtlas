"""Exercise the GTK client and desktop services on a private session bus."""
import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile

import gi
from gi.repository import Gio, GLib

from atlas_harness import Atlas, eventually


SERVICE = "io.github.devatlas.DevAtlas.SearchProvider"
OBJECT = "/io/github/devatlas/DevAtlas/SearchProvider"
INTERFACE = "org.gnome.Shell.SearchProvider2"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", default="target/debug")
    parser.add_argument("--app", default="desktop/devatlas-desktop", type=Path)
    parser.add_argument("--flatpak", action="store_true")
    parser.add_argument("--flatpak-only", action="store_true")
    parser.add_argument("--host-only", action="store_true")
    parser.add_argument("--provider", default="desktop/devatlas-session-service", type=Path)
    args = parser.parse_args()
    app = args.app.resolve()
    provider_path = args.provider.resolve()
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    with tempfile.TemporaryDirectory(prefix="m2-desktop-") as directory:
        base = Path(directory)
        root = base / "project"
        root.mkdir()
        (root / "precision.txt").write_text("private shell preview text\n")
        user = Atlas(base / "session", args.bin_dir, False)
        env = user.env | {
            "DEVATLAS_CLI": str(user.bin_dir / "devatlas"), "DEVATLAS_DESKTOP": str(app),
            "GTK_USE_PORTAL": "0", "GIO_USE_VFS": "local", "GSETTINGS_BACKEND": "memory",
            "GSK_RENDERER": "cairo",
        }
        with user:
            root_id = user.add(root)
            user.wait(root_id)
            if not args.flatpak_only and not args.host_only:
                provider = subprocess.Popen([provider_path], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                gui = None
                gui_log = base / "gtk.log"
                try:
                    def ready():
                        variant = bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus",
                                                "org.freedesktop.DBus", "NameHasOwner",
                                                GLib.Variant("(s)", (SERVICE,)), GLib.VariantType("(b)"),
                                                Gio.DBusCallFlags.NONE, 1000, None)
                        return variant.unpack()[0]

                    eventually(ready)

                    def call(method, signature, values, result_type):
                        result = bus.call_sync(SERVICE, OBJECT, INTERFACE, method, GLib.Variant(signature, values),
                                               GLib.VariantType(result_type), Gio.DBusCallFlags.NONE, 2500, None)
                        return result.unpack()

                    assert call("GetInitialResultSet", "(as)", (["precision"],), "(as)") == ([],)
                    user.json("roots", "shell", root_id, "on")
                    ids, = call("GetInitialResultSet", "(as)", (["precision"],), "(as)")
                    assert len(ids) == 1 and re.fullmatch(r"[0-9a-f-]{36}", ids[0]), ids
                    newer, = call("GetSubsearchResultSet", "(asas)", (ids, ["precision", "txt"]), "(as)")
                    assert len(newer) == 1 and newer != ids, newer
                    results, = call("GetResultMetas", "(as)", (newer,), "(aa{sv})")
                    assert results[0]["name"] == "precision.txt" and "description" not in results[0]
                    hit = user.json("search", "--shell-only", "precision")["hits"][0]
                    assert hit["snippet"] == ""
                    user.json("roots", "shell", root_id, "off")
                    assert call("GetResultMetas", "(as)", (ids,), "(aa{sv})") == ([],)
                    assert user.run("resolve", "--shell-only", hit["id"], check=False).returncode
                    with gui_log.open("w") as log:
                        gui = subprocess.Popen([app, "--query", "precision"], env=env,
                                               stdout=subprocess.DEVNULL, stderr=log)

                    def active():
                        if gui.poll() is not None:
                            raise RuntimeError(gui_log.read_text())
                        return bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus",
                                             "org.freedesktop.DBus", "NameHasOwner",
                                             GLib.Variant("(s)", ("io.github.devatlas.DevAtlas",)),
                                             GLib.VariantType("(b)"), Gio.DBusCallFlags.NONE, 1000, None).unpack()[0]

                    eventually(active, timeout=35)
                    GLib.usleep(600_000)
                    subprocess.run([app, "--settings"], env=env, check=True, capture_output=True, timeout=35)
                    subprocess.run([app, "--hit", hit["id"]], env=env, check=True, capture_output=True, timeout=35)
                    subprocess.run([app, "--inspect", str(root / "precision.txt")], env=env, check=True,
                                   capture_output=True, timeout=35)
                    if user.run("--version").stdout.startswith("devatlas 0.3"):
                        subprocess.run([app, "--lineage", str(root / "precision.txt")], env=env,
                                       check=True, capture_output=True, timeout=25)
                    call("LaunchSearch", "(asu)", (["precision"], 0), "()")
                    user.json("roots", "shell", root_id, "on")
                    new_ids, = call("GetInitialResultSet", "(as)", (["precision"],), "(as)")
                    call("ActivateResult", "(sasu)", (new_ids[0], ["precision"], 0), "()")
                    GLib.usleep(750_000)
                finally:
                    if gui is not None and gui.poll() is None:
                        gui.terminate()
                        try:
                            gui.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            gui.kill()
                            gui.wait(timeout=5)
                        output = gui_log.read_text()
                        assert "JS ERROR" not in output and "Gjs-CRITICAL" not in output, output
                    provider.terminate()
                    error = provider.communicate(timeout=5)[1]
                    assert "JS ERROR" not in error and "Gjs-CRITICAL" not in error, error

            if args.flatpak or args.flatpak_only or args.host_only:
                host = subprocess.Popen([provider_path, "--host"], env=env, text=True,
                                        stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                try:
                    host_name = "io.github.devatlas.DevAtlas.Host"

                    def host_ready():
                        return bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus",
                                             "org.freedesktop.DBus", "NameHasOwner",
                                             GLib.Variant("(s)", (host_name,)), GLib.VariantType("(b)"),
                                             Gio.DBusCallFlags.NONE, 1000, None).unpack()[0]

                    eventually(host_ready)
                    for forbidden in [
                        ["vault", "search", root_id, "private"],
                        ["capture", "import-frame", root_id],
                        ["inspect", "--", "/tmp/outside"],
                        ["storage", "apply", "invented", "--approve", "invented"],
                        ["restore", "apply", "invented", "--approve", "invented"],
                        ["run", "--root", root_id, "--", "/bin/true"],
                    ]:
                        try:
                            bus.call_sync(host_name, "/io/github/devatlas/DevAtlas/Host", host_name,
                                          "Request", GLib.Variant("(as)", [forbidden]),
                                          GLib.VariantType("(s)"), Gio.DBusCallFlags.NONE, 1200, None)
                            raise AssertionError(f"Host bridge accepted {forbidden[0]}")
                        except GLib.Error as error:
                            assert "accepts scoped search and status" in error.message, error

                    script = """
const {Gio, GLib} = imports.gi;
const host = 'io.github.devatlas.DevAtlas.Host';
const reply = (args) => Gio.DBus.session.call_sync(
    host, '/io/github/devatlas/DevAtlas/Host', host, 'Request',
    new GLib.Variant('(as)', [args]), new GLib.VariantType('(s)'), Gio.DBusCallFlags.NONE, 5000, null
).deepUnpack()[0];
if (JSON.parse(reply(['search', '--', 'precision'])).hits.length !== 1)
    throw new Error('scoped host search failed');
let denied = false;
try { reply(['roots', 'add', '/']); } catch (_) { denied = true; }
if (!denied)
    throw new Error('the sandbox bridge accepted a host mutation');
print('Flatpak sandbox verified scoped host search and denied root changes.');
"""
                    if args.host_only:
                        print("Scoped GJS desktop host blocked private capture, arbitrary paths and mutation")
                        return
                    output = subprocess.run(["flatpak", "run", "--user", "--no-a11y-bus", "--command=gjs",
                                             "io.github.devatlas.DevAtlas.Sandbox", "-c", script], capture_output=True,
                                            text=True, timeout=30)
                    assert output.returncode == 0, output.stderr
                    print(output.stdout.strip())
                finally:
                    host.terminate()
                    assert "JS ERROR" not in host.communicate(timeout=5)[1]

    if not args.flatpak_only:
        print("Verified GTK search and settings launch, validated inspection, and GNOME Shell D-Bus privacy and activation.")


if __name__ == "__main__":
    main()
