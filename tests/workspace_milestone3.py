"""Offline workspace snapshot and Git preflight acceptance."""
import argparse
import json
import subprocess
import tempfile
from pathlib import Path

from atlas_harness import Atlas


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--pipes", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="atlas-workspace-") as directory:
        base = Path(directory)
        project = base / "project"
        project.mkdir()
        (project / "Cargo.lock").write_text("pinned fixture environment")
        (project / "app.py").write_text("print('CUDA incident source')\n")

        def git(*command):
            return subprocess.check_output(["/usr/bin/git", "-C", project, *command], text=True)

        git("init", "-q")
        git("add", ".")
        git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.test",
            "commit", "-qm", "Initial workspace")
        atlas = Atlas(base / "atlas", args.bin_dir, args.pipes).start()
        try:
            root = atlas.add(project)
            snapshot = atlas.json("workspace", "capture", root, "Incident")
            assert snapshot["schema"] == 1 and snapshot["cwd"] == "."
            assert snapshot["repository"]["dirty"] is False
            assert snapshot["environment"][0]["path"] == "Cargo.lock"
            assert atlas.json("workspace", "preflight-git", snapshot["id"])["reuse"]
            raw = snapshot | {"schema": 0, "cwd": ""}
            imported = subprocess.run(
                [atlas.bin_dir / "devatlas", "workspace", "import", root], env=atlas.env,
                input=json.dumps(raw), text=True, capture_output=True, check=True,
            )
            migrated = json.loads(imported.stdout)
            assert migrated["schema"] == 1 and migrated["cwd"] == "."
            assert migrated["id"] != snapshot["id"]
            (project / "app.py").write_text("dirty unsaved work")
            assert atlas.run("workspace", "preflight-git", snapshot["id"], check=False).returncode != 0
            fresh = atlas.json("workspace", "preflight-git", snapshot["id"], "reconstruction")
            assert not fresh["reuse"] and fresh["source"]["dirty"]
            (project / "occupied").mkdir()
            for destination in ["occupied", "../traverse", ".git", "."]:
                assert atlas.run("workspace", "preflight-git", snapshot["id"], destination, check=False).returncode != 0
            git("config", "filter.fixture.process", "/bin/false")
            assert atlas.run("workspace", "preflight-git", snapshot["id"], "fresh", check=False).returncode != 0
            assert (project / "app.py").read_text() == "dirty unsaved work"
        finally:
            atlas.stop()


if __name__ == "__main__":
    main()
