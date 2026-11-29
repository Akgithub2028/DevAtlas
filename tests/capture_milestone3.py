"""Verify private capture using a temporary Secret Service and SQLCipher vault."""
import argparse
import json
import os
import subprocess
import tempfile
from pathlib import Path

from atlas_harness import Atlas, eventually


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--pipes", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="atlas-capture-") as directory:
        base = Path(directory)
        project = base / "project"
        project.mkdir()
        (project / "source.py").write_text("print('evidence in indexed workspace')\n")
        atlas = Atlas(base / "atlas", args.bin_dir, args.pipes).start()
        root = atlas.add(project)
        try:
            assert not atlas.json("vault", "status")["unlocked"]
            run = ["run", "--root", root]
            assert atlas.run(*run, "--capture", "terminal", "--", "/bin/true",
                             check=False).returncode != 0
            atlas.run("vault", "unlock")
            atlas.run(*run, "--", "/bin/echo", "unrecorded-by-default")
            assert not atlas.json("vault", "search", root, "unrecorded")
            atlas.run(*run, "--capture", "terminal", "--", "/bin/sh", "-c",
                      "printf '\\033[31mCUDA_RECORDED_ERROR\\033[0m\\npassword=SYNTHETIC_ONLY_SECRET\\n'")
            hits = atlas.json("vault", "search", root, "CUDA_RECORDED_ERROR")
            assert len(hits) == 1 and hits[0]["kind"] == "terminal", hits
            assert "SYNTHETIC_ONLY_SECRET" not in json.dumps(hits)
            result = atlas.json("search", "--root", root, "CUDA_RECORDED_ERROR")
            assert not result.get("hits"), result
            data = Path(atlas.env["XDG_DATA_HOME"]) / "devatlas"
            cipher = (data / "capture.sqlcipher").read_bytes()
            assert not cipher.startswith(b"SQLite format 3")
            for byte_file in data.rglob("*"):
                if byte_file.is_file():
                    raw = byte_file.read_bytes()
                    assert b"CUDA_RECORDED_ERROR" not in raw and b"SYNTHETIC_ONLY_SECRET" not in raw, byte_file
            atlas.run("vault", "lock")
            assert atlas.run("vault", "search", root, "CUDA_RECORDED_ERROR",
                             check=False).returncode != 0
            atlas.run("vault", "unlock")
            proc = subprocess.Popen(
                [atlas.bin_dir / "devatlas", *run, "--capture", "terminal", "--", "/bin/sh", "-c",
                 "echo BEFORE_PAUSE; read ready; echo PAUSED_CONTENT; read ready; echo AFTER_RESUME"],
                env=atlas.env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                stdin=subprocess.PIPE,
            )
            try:
                run_id = proc.stderr.readline().split()[-1]
                assert proc.stdout.readline().strip() == "BEFORE_PAUSE"
                atlas.run("capture", "pause", run_id)
                proc.stdin.write("continue\n")
                proc.stdin.flush()
                assert proc.stdout.readline().strip() == "PAUSED_CONTENT"
                # Allow the capture thread to observe the pause before resuming.
                eventually(lambda: atlas.json("capture", "pause", run_id)["capture"] == "paused")
                atlas.run("capture", "resume", run_id)
                proc.stdin.write("continue\n")
                proc.stdin.flush()
                assert proc.wait(timeout=10) == 0
                assert not atlas.json("vault", "search", root, "PAUSED_CONTENT")
                assert atlas.json("vault", "search", root, "AFTER_RESUME")
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=5)
                proc.stdin.close()
                proc.stdout.close()
                proc.stderr.close()
            # Age a disposable encrypted record to exercise seven-day expiry.
            installed = atlas.bin_dir.parent / "lib" / "devatlas" / "sqlcipher"
            fixture_bin = Path(os.environ.get("DEVATLAS_TEST_TOOL_DIR", "/usr/bin"))
            cipher_tool = installed if installed.is_file() else fixture_bin / "sqlcipher"
            adjacent = atlas.bin_dir / "secret-tool"
            secret_tool = adjacent if adjacent.is_file() else fixture_bin / "secret-tool"
            if cipher_tool.is_file() and secret_tool.is_file():
                vault_id = (data / "vault-id").read_text()
                key = subprocess.check_output(
                    [secret_tool, "lookup", "application", "io.github.devatlas.DevAtlas", "vault", vault_id],
                    env=atlas.env, text=True, timeout=10).strip()
                assert len(key) == 64 and all(char in "0123456789abcdef" for char in key)
                for file in data.rglob("*"):
                    if file.is_file():
                        assert key.encode() not in file.read_bytes(), file
                cmd = [cipher_tool, "-batch", "-init", "/dev/null", data / "capture.sqlcipher"]
                sql = f'PRAGMA key = "x\'{key}\'"; UPDATE captures SET utc_ms=1;'
                subprocess.run(cmd, input=sql, text=True, check=True, capture_output=True, timeout=10)
                assert not atlas.json("vault", "search", root, "AFTER_RESUME")
            atlas.run("vault", "purge", root, "--yes")
            assert not atlas.json("vault", "search", root, "CUDA_RECORDED_ERROR")
        finally:
            atlas.stop()


if __name__ == "__main__":
    main()
