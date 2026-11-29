"""Exercise run provenance through the installed-style CLI and daemon."""
import argparse
import json
import os
import signal
import subprocess
import tempfile
from pathlib import Path

from atlas_harness import Atlas, eventually


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--pipes", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="atlas-provenance-") as directory:
        base = Path(directory)
        project = base / "project"
        project.mkdir()
        def git(*command):
            return subprocess.check_output(["/usr/bin/git", "-C", project, *command], text=True)

        git("init", "-q")
        (project / "input").write_text("first version")
        (project / "Cargo.lock").write_text("fixture lockfile")
        git("add", "input", "Cargo.lock")
        git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.test",
            "commit", "-qm", "initial")
        head = git("rev-parse", "HEAD").strip()
        (project / ".env").write_text("SYNTHETIC_PROVENANCE_SECRET")
        atlas = Atlas(base / "atlas", args.bin_dir, args.pipes).start()
        try:
            root = atlas.add(project)
            run = ["run", "--root", root]
            result = atlas.run(*run, "--input", "input", "--output", "output", "--",
                               "/bin/sh", "-c", "cp input output; printf changed > input; exit 7", "SYNTHETIC_ARGV_SECRET",
                               check=False)
            assert result.returncode == 7, result.stderr
            record, = atlas.json("runs", root)
            assert record["exit_code"] == 7 and record["state"] == "completed"
            context = record["context"]
            assert context["repository"]["oid"] == head and context["repository"]["dirty"]
            assert context["repository"]["worktree"] == "."
            assert context["program_family"] == "sh" and context["argv_items"] == 4
            assert context["lockfiles"][0]["path"] == "Cargo.lock"
            candidate = atlas.json("lineage", root, "output")
            assert candidate["producer_state"] == "candidate", candidate
            assert not any(edge["relation"] == "produced" for edge in candidate["edges"])
            (project / "output").unlink()
            assert atlas.json("lineage", root, "output")["producer_state"] == "unknown"
            assert record["outputs"][0]["before"] is None
            assert record["outputs"][0]["after"]["digest"] == record["inputs"][0]["before"]["digest"]
            assert record["inputs"][0]["after"]["digest"] != record["inputs"][0]["before"]["digest"]
            for path in [".env", "../elsewhere", "link"]:
                (project / "link").unlink(missing_ok=True)
                (project / "link").symlink_to(project / ".env")
                assert atlas.run(*run, "--input", path, "--", "/bin/true", check=False).returncode != 0
            for interrupted in [False, True]:
                process = subprocess.Popen(
                    [atlas.bin_dir / "devatlas", *run, "--", "/bin/sh", "-c",
                     "echo $$; exec /bin/sleep 20"], env=atlas.env,
                    stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                    text=True, start_new_session=True,
                )
                child = int(process.stdout.readline())
                try:
                    eventually(lambda: any(row["state"] == "started" for row in atlas.json("runs", root)))
                    process.send_signal(signal.SIGKILL if interrupted else signal.SIGTERM)
                    assert process.wait(timeout=5) == -(signal.SIGKILL if interrupted else signal.SIGTERM)
                    if interrupted:
                        os.kill(child, signal.SIGKILL)
                    records = atlas.json("runs", root)
                    if interrupted:
                        assert any(row["state"] == "interrupted" for row in records), records
                    else:
                        assert any(row["signal"] == signal.SIGTERM for row in records), records
                finally:
                    if process.poll() is None:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.wait(timeout=5)
                    process.stdout.close()
            notebook = project / "fixture.ipynb"
            notebook.write_text(json.dumps({"cells": [
                {"id": "cell1", "cell_type": "code", "source": ["synthetic notebook"]}
            ]}))
            atlas.run(*run, "--input", notebook.name, "--", "/bin/true")
            revision = atlas.json("runs", root)[0]["inputs"][0]["before"]["digest"]
            for execution in ["1" * 32, "2" * 32]:
                result = atlas.run(*run, "--artifacts", "notebook", "--output", "output",
                                   "--", "/bin/sh", "-ec",
                                   'printf artifact > output; "$1" artifact register output output "$2" "$3" cell1 "$4"',
                                   "fixture", atlas.bin_dir / "devatlas", notebook.name, revision, execution)
                assert result.stdout.strip()
            registrations = atlas.json("artifact", "list", root)
            assert {entry["cell"]["execution"] for entry in registrations} == {"1" * 32, "2" * 32}
            assert len({entry["run"] for entry in registrations}) == 2
            graph = atlas.json("lineage", root, "output")
            assert graph["producer_state"] == "observed", graph
            assert len([edge for edge in graph["edges"] if edge["relation"] == "produced"]) == 2
            exported = atlas.json("lineage", "export", root, "output")
            imported = subprocess.run([atlas.bin_dir / "devatlas", "lineage", "import", root],
                                      env=atlas.env, text=True, input=json.dumps(exported), capture_output=True)
            assert imported.returncode == 0, imported.stderr
            attributed = atlas.json("lineage", root, "output")
            assert any(edge["evidence"] == "attributed" for edge in attributed["edges"])
            exported["edges"][0]["path"] = "../outside"
            denied = subprocess.run([atlas.bin_dir / "devatlas", "lineage", "import", root],
                                    env=atlas.env, text=True, input=json.dumps(exported), capture_output=True)
            assert denied.returncode != 0
            # Two unrelated processes span the same output mutation.
            concurrent = []
            try:
                for _ in range(2):
                    proc = subprocess.Popen(
                        [atlas.bin_dir / "devatlas", *run, "--output", "contested",
                         "--", "/bin/sleep", "1"], env=atlas.env,
                        stderr=subprocess.PIPE, text=True,
                    )
                    concurrent.append(proc)
                    assert proc.stderr.readline().startswith("devatlas run ")
                (project / "contested").write_text("unrelated process wrote this")
                for proc in concurrent:
                    assert proc.wait(timeout=5) == 0
                history = atlas.json("lineage", root, "contested")
                assert history["producer_state"] == "competing", history
                assert len(history["competing_candidates"]) == 2
                assert not any(edge["evidence"] == "observed" for edge in history["edges"])
            finally:
                for proc in concurrent:
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait(timeout=5)
                    proc.stderr.close()

            assert atlas.run("artifact", "register", "output", "output", check=False).returncode != 0
            assert atlas.run(*run, "--artifacts", "on", "--", atlas.bin_dir / "devatlas",
                             "artifact", "register", "output", "output", check=False).returncode != 0
            events = atlas.json("timeline", root)["events"]
            assert any(event["kind"] == "run" and event["source"]["state"] == "interrupted"
                       for event in events), events
            records = json.dumps(atlas.json("runs", root))
            assert "SYNTHETIC_PROVENANCE_SECRET" not in records
            assert "SYNTHETIC_ARGV_SECRET" not in records
            assert str(project) not in records
        finally:
            atlas.stop()


if __name__ == "__main__":
    main()
