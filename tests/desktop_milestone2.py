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
            provider = subprocess.Popen([provider_path], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            gui = None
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
                gui = subprocess.Popen([app, "--query", "precision"], env=env, text=True,
                                       stdout=subprocess.PIPE, stderr=subprocess.PIPE)

                def active():
                    if gui.poll() is not None:
                        raise RuntimeError(gui.communicate()[1])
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
                call("LaunchSearch", "(asu)", (["precision"], 0), "()")
                user.json("roots", "shell", root_id, "on")
                new_ids, = call("GetInitialResultSet", "(as)", (["precision"],), "(as)")
                call("ActivateResult", "(sasu)", (new_ids[0], ["precision"], 0), "()")
                GLib.usleep(750_000)
            finally:
                if gui is not None and gui.poll() is None:
                    gui.terminate()
                    output = gui.communicate(timeout=5)[1]
                    assert "JS ERROR" not in output and "Gjs-CRITICAL" not in output, output
                provider.terminate()
                error = provider.communicate(timeout=5)[1]
                assert "JS ERROR" not in error and "Gjs-CRITICAL" not in error, error

    print("Verified GTK search and settings launch, validated inspection, and GNOME Shell D-Bus privacy and activation.")


if __name__ == "__main__":
    main()
