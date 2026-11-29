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
        (project / "input").write_text("first version")
        (project / ".env").write_text("SYNTHETIC_PROVENANCE_SECRET")
        atlas = Atlas(base / "atlas", args.bin_dir, args.pipes).start()
        try:
            root = atlas.add(project)
            run = ["run", "--root", root]
            result = atlas.run(*run, "--input", "input", "--output", "output", "--",
                               "/bin/sh", "-c", "cp input output; printf changed > input; exit 7",
                               check=False)
            assert result.returncode == 7, result.stderr
            record, = atlas.json("runs", root)
            assert record["exit_code"] == 7 and record["state"] == "completed"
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
            assert "SYNTHETIC_PROVENANCE_SECRET" not in json.dumps(atlas.json("runs", root))
        finally:
            atlas.stop()


if __name__ == "__main__":
    main()
