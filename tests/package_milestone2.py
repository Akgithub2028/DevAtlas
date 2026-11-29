"""Check installed layout, catalog compatibility, explicit deletion, and portability."""
import argparse
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile

from atlas_harness import Atlas, incident


def invoke(*argv, **kwargs):
    return subprocess.run(argv, check=True, capture_output=True, text=True, timeout=60, **kwargs)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--deb", type=Path, required=True)
    parser.add_argument("--previous", type=Path, required=True)
    parser.add_argument("--appimage", type=Path, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="atlas-m2-packages-") as temporary:
        base = Path(temporary)
        installed = base / "installed"
        previous = base / "previous"
        invoke("dpkg-deb", "-x", args.deb.resolve(), installed)
        invoke("dpkg-deb", "-x", args.previous.resolve(), previous)
        for relative in (
            "usr/bin/devatlas", "usr/bin/devatlasd", "usr/lib/systemd/user/devatlas.service",
            "usr/lib/devatlas/devatlas-desktop", "usr/lib/devatlas/provider.mjs",
            "usr/share/devatlas/model-packs.json",
            "usr/share/dbus-1/services/io.github.devatlas.DevAtlas.SearchProvider.service",
            "usr/share/dbus-1/services/io.github.devatlas.DevAtlas.Host.service",
            "usr/share/gnome-shell/search-providers/io.github.devatlas.DevAtlas.search-provider.ini",
            "usr/share/nautilus-python/extensions/devatlas.py",
            "usr/share/metainfo/io.github.devatlas.DevAtlas.metainfo.xml",
        ):
            assert (installed / relative).is_file(), relative
        launcher = installed / "usr/share/applications/io.github.devatlas.DevAtlas.desktop"
        invoke("desktop-file-validate", launcher)

        source = incident(base / "repo")
        data = base / "service"
        with Atlas(data, previous / "usr/bin", False) as old:
            root = old.add(source)
            old.wait(root)
            hit = old.json("search", "--literal", "CUDA:0")["hits"][0]
        with Atlas(data, installed / "usr/bin", False) as current:
            current.wait(root)
            resolved = current.json("resolve", hit["id"])["hits"][0]
            assert resolved["path"] == hit["path"] and resolved["revision"] == hit["revision"]
            assert current.run("data", "delete", "--yes", check=False).returncode != 0

        catalog = data / "data/devatlas/catalog.sqlite"
        with sqlite3.connect(catalog) as sql:
            version = sql.execute("pragma user_version").fetchone()[0]
        assert version >= 9
        old_daemon = previous / "usr/bin/devatlasd"
        downgrade = subprocess.run([old_daemon, "--foreground"], env=current.env,
                                   capture_output=True, text=True, timeout=5)
        assert downgrade.returncode != 0 and "startup failed" in downgrade.stderr
        with sqlite3.connect(catalog) as sql:
            assert sql.execute("pragma user_version").fetchone()[0] == version

        # Removing binaries and desktop assets leaves the user's data available.
        # Use the newly built package again for the separate deletion action.
        removed = installed.rename(base / "removed-package")
        assert catalog.exists()
        cli = removed / "usr/bin/devatlas"
        invoke(cli, "data", "delete", "--yes", env=current.env)
        assert not catalog.exists() and source.is_dir()

        image = args.appimage.resolve()
        portable = current.env | {"APPIMAGE_EXTRACT_AND_RUN": "1",
                                  "DBUS_SESSION_BUS_ADDRESS": f"unix:path={base / 'no-session-bus'}"}
        assert invoke(image, "--cli", "--version", env=portable).stdout.startswith("devatlas 0.2.")
        data = Path(portable["XDG_DATA_HOME"])
        provider_path = Path("gnome-shell/search-providers/io.github.devatlas.DevAtlas.search-provider.ini")
        legacy_provider = data / provider_path
        legacy_provider.parent.mkdir(parents=True)
        legacy_provider.write_text((removed / "usr/share" / provider_path).read_text())
        invoke(image, "--register", env=portable)
        provider = data / "devatlas-desktop" / provider_path
        assert provider.is_file() and not legacy_provider.exists()
        entry = data / "applications/io.github.devatlas.DevAtlas.desktop"
        assert entry.is_file()
        invoke("desktop-file-validate", entry)
        invoke(image, "--unregister", env=portable)
        assert not entry.exists() and not provider.exists()
    print("Verified Debian contents, indexed-root upgrade, blocked downgrade, explicit data deletion and AppImage registration.")


if __name__ == "__main__":
    main()
