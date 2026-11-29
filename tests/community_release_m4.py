#!/usr/bin/env python3
"""Verify the Community package, a 0.3 catalog upgrade and portable entry points."""

import argparse
import os
from pathlib import Path
import subprocess
import tempfile

from atlas_harness import Atlas


def call(*args, **kwargs):
    return subprocess.run(args, check=True, capture_output=True, text=True, timeout=45, **kwargs).stdout


def test_packages(current, previous, image, version):
    with tempfile.TemporaryDirectory(prefix="devatlas-community-release-") as directory:
        root = Path(directory)
        unpacked, old = root / "current", root / "last"
        call("dpkg-deb", "-x", current, unpacked)
        call("dpkg-deb", "-x", previous, old)
        binary = unpacked / "usr/bin"
        local_cli = binary / "devatlas"
        assert call(local_cli, "--version").strip() == f"devatlas {version}"
        assert (binary / "devatlas-remote").stat().st_mode & 0o111
        desktop = unpacked / "usr/share/applications/io.github.devatlas.DevAtlas.desktop"
        call("desktop-file-validate", desktop)
        module = unpacked / "usr/lib/devatlas/screen-capture.mjs"
        assert module.is_file()
        source = root / "approved-source"
        source.mkdir()
        path = source / "offline.txt"
        path.write_text("local Community release acceptance\n")
        state = root / "upgrade"
        with Atlas(state, old / "usr/bin", False) as first:
            approved = first.add(source)
            first.wait(approved)
            hit = first.json("search", "--literal", "Community release acceptance")["hits"][0]
        with Atlas(state, binary, False) as updated:
            assert updated.json("account", "status") == {"configured": False, "signed_in": False}
            approved_roots = updated.json("roots", "list")["roots"]
            assert approved in {entry["id"] for entry in approved_roots}
            current_hit = updated.json("resolve", hit["id"])["hits"][0]
            assert current_hit["path"] == str(path) and current_hit["revision"] == hit["revision"]
            assert updated.json("search", "--literal", "Community release acceptance")["hits"][0]["id"] == hit["id"]
            appimage_env = updated.env | {"APPIMAGE_EXTRACT_AND_RUN": "1",
                "DBUS_SESSION_BUS_ADDRESS": f"unix:path={root / 'no-session-bus'}"}
            assert call(image, "--cli", "--version", env=appimage_env).strip() == f"devatlas {version}"
            call(image, "--register", env=appimage_env)
            exported = Path(appimage_env["XDG_DATA_HOME"]) / "applications" / desktop.name
            call("desktop-file-validate", exported)
            call(image, "--unregister", env=appimage_env)
            assert not exported.exists()
        clean = root / "clean"
        with Atlas(clean, binary, False) as fresh:
            assert fresh.json("roots", "list")["roots"] == []
            assert fresh.json("remote", "list") == []
            assert fresh.json("status")["files"] == 0
    print("PASS Community package contents, clean start, 0.3 catalog upgrade, account-free search and AppImage registration")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--deb", required=True, type=Path)
    parser.add_argument("--previous", required=True, type=Path)
    parser.add_argument("--appimage", required=True, type=Path)
    parser.add_argument("--version", required=True)
    args = parser.parse_args()
    test_packages(args.deb.resolve(), args.previous.resolve(), args.appimage.resolve(), args.version)
