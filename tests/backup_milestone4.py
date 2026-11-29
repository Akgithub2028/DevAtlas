#!/usr/bin/env python3
"""Verify explicit, local-only backup selection and protected paths."""

import argparse
from pathlib import Path
import subprocess
import tempfile

from atlas_harness import Atlas


def main(bin_dir):
    with tempfile.TemporaryDirectory(prefix="atlas-m4-selection-") as directory:
        base = Path(directory)
        project, outside = base / "project", base / "outside"
        project.mkdir()
        outside.mkdir()
        payload = "synthetic source payload\n"
        (project / "source.txt").write_text(payload)
        (project / ".env").write_text("LOCAL_CREDENTIAL_MARKER=fixture\n")
        (project / "commands.log").write_text("PRIVATE_LOG_MARKER\n")
        (project / "preview.png").write_bytes(b"PRIVATE_SCREEN_MARKER")
        (outside / "external.txt").write_text("OUTSIDE_ROOT_MARKER\n")
        (project / "external.txt").symlink_to(outside / "external.txt")
        with Atlas(base / "atlas", bin_dir, False) as atlas:
            root = atlas.add(project)
            separate = atlas.add(outside)
            atlas.wait(root)
            atlas.wait(separate)
            snapshot = atlas.json("workspace", "capture", root, "Approved workspace")
            foreign = atlas.json("workspace", "capture", separate, "Outside workspace")
        logical = "a1" * 16
        prefix = ("backup", "preview", root, logical)

        def preview(*args, check=True):
            return subprocess.run([atlas.bin_dir / "devatlas", *prefix, *args], env=atlas.env,
                                  check=check, capture_output=True, text=True, timeout=10)

        empty = atlas.json(*prefix)["selection"]
        assert empty["metadata"] == [] and empty["explicit_files"] == [] and empty["bytes"] == 0
        metadata = atlas.json(*prefix, "--snapshot", snapshot["id"])
        selection = metadata["selection"]
        assert selection["logical_root"] == logical
        assert [item["snapshot"] for item in selection["metadata"]] == [snapshot["id"]]
        assert selection["explicit_files"] == [] and selection["bytes"] > 0
        text = preview("--snapshot", snapshot["id"]).stdout
        for unexpected in (payload.strip(), str(project), "commands.log", "preview.png", ".env", "MARKER"):
            assert unexpected not in text, text
        data = atlas.json(*prefix, "--snapshot", snapshot["id"], "--file", "source.txt", "--file", "source.txt")
        assert len(data["selection"]["explicit_files"]) == 1
        assert data["selection"]["bytes"] == selection["bytes"] + len(payload)
        assert data["selection_digest"] != metadata["selection_digest"]
        assert data == atlas.json(*prefix, "--file", "source.txt", "--snapshot", snapshot["id"])
        (project / "source.txt").write_text(payload + "updated\n")
        assert atlas.json(*prefix, "--file", "source.txt", "--snapshot", snapshot["id"])["selection_digest"] != data["selection_digest"]
        for path in (".env", "../outside/external.txt", "external.txt", str(outside / "external.txt"), "."):
            assert preview("--file", path, check=False).returncode, path
        assert preview("--snapshot", foreign["id"], check=False).returncode
    print("PASS opt-in metadata and explicit-file preview, stable approval digest, and protected scope denial")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, required=True)
    main(parser.parse_args().bin_dir)
