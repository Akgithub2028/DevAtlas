"""Offline workspace snapshot and Git preflight acceptance."""
import argparse
import json
import subprocess
import sqlite3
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
            plan = atlas.json("restore", "plan", snapshot["id"], "--fresh", "reconstruction")
            plan_id = plan["plan"]["id"]
            assert plan["journal"]["state"] == "planned"
            assert not (project / "reconstruction").exists()
            assert atlas.run("restore", "apply", plan_id, "--approve", "wrong",
                             check=False).returncode != 0
            result = atlas.json("restore", "apply", plan_id, "--approve", plan["hash"])
            assert result["journal"]["state"] == "success", result
            assert (project / "reconstruction" / "app.py").read_text() == "print('CUDA incident source')\n"
            assert atlas.json("restore", "apply", plan_id, "--approve", plan["hash"]) == result
            user_file = project / "reconstruction" / "user-work"
            user_file.write_text("preserve me")
            assert atlas.run("restore", "rollback", plan_id, "--approve", plan["hash"],
                             check=False).returncode != 0
            assert user_file.read_text() == "preserve me"
            user_file.unlink()
            result = atlas.json("restore", "rollback", plan_id, "--approve", plan["hash"])
            assert result["journal"]["state"] == "rolled_back"
            stale = atlas.json("restore", "plan", snapshot["id"], "--fresh", "stale")
            (project / "stale").mkdir()
            assert atlas.run("restore", "apply", stale["plan"]["id"], "--approve", stale["hash"],
                             check=False).returncode != 0
            # Recreate the durable state left after STARTED was committed and
            # before Git ran. Reapplying the approved plan must resume the safe step.
            resume = atlas.json("restore", "plan", snapshot["id"], "--fresh", "resume")
            resume_id = resume["plan"]["id"]
            db_path = Path(atlas.env["XDG_DATA_HOME"]) / "devatlas" / "community.sqlite"
            with sqlite3.connect(db_path) as db:
                resume["journal"]["state"] = "started"
                db.execute("UPDATE records SET body=? WHERE id=?",
                           (json.dumps(resume).encode(), resume_id))
            applied = atlas.json("restore", "apply", resume_id, "--approve", resume["hash"])
            assert applied["journal"]["state"] == "success", applied
            assert (project / "resume" / "app.py").exists()
            assert atlas.json("restore", "rollback", resume_id, "--approve", resume["hash"])["journal"]["state"] == "rolled_back"
            # An interruption with an object present may represent user work.
            ambiguous = atlas.json("restore", "plan", snapshot["id"], "--fresh", "ambiguous")
            ambiguous_id = ambiguous["plan"]["id"]
            (project / "ambiguous").mkdir()
            (project / "ambiguous" / "preserve").write_text("original")
            with sqlite3.connect(db_path) as db:
                ambiguous["journal"]["state"] = "started"
                db.execute("UPDATE records SET body=? WHERE id=?",
                           (json.dumps(ambiguous).encode(), ambiguous_id))
            assert atlas.run("restore", "apply", ambiguous_id, "--approve", ambiguous["hash"],
                             check=False).returncode != 0
            assert atlas.json("restore", "inspect", ambiguous_id)["journal"]["state"] == "needs_review"
            assert (project / "ambiguous" / "preserve").read_text() == "original"
            git("config", "filter.fixture.process", "/bin/false")
            assert atlas.run("workspace", "preflight-git", snapshot["id"], "fresh", check=False).returncode != 0
            assert (project / "app.py").read_text() == "dirty unsaved work"
        finally:
            atlas.stop()


if __name__ == "__main__":
    main()
