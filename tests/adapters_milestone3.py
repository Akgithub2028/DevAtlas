"""Verify safe adapter launches against local tmux and a pre-existing Docker image."""
import argparse
import json
import os
import subprocess
import tempfile
import time
import uuid
from pathlib import Path

from atlas_harness import Atlas, eventually


def checked(argv, **kwargs):
    return subprocess.run(argv, check=True, text=True, capture_output=True, timeout=45, **kwargs).stdout


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--pipes", action="store_true")
    parser.add_argument("--tmux", type=Path)
    parser.add_argument("--compose-image")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="atlas-adapters-") as directory:
        base = Path(directory)
        project = base / "project"
        project.mkdir()
        (project / "sub").mkdir()
        (project / "sub" / "app.py").write_text("print('workspace fixture')\n")
        compose_file = project / "compose.json"
        if args.compose_image:
            compose_file.write_text(json.dumps({"services": {
                "demo": {"image": args.compose_image, "profiles": ["test"]}
            }}))
        git = ["/usr/bin/git", "-C", project]
        checked([*git, "init", "-q"])
        checked([*git, "add", "."])
        checked([*git, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.test",
                 "commit", "-qm", "Adapter fixture"])
        atlas = Atlas(base / "atlas", args.bin_dir, args.pipes).start()
        try:
            root = atlas.add(project)
            snapshot = atlas.json("workspace", "capture", root, "Offline adapter fixture")
            if args.tmux:
                exercise_tmux(atlas, args.tmux, project, snapshot)
            if args.compose_image:
                exercise_compose(atlas, project, snapshot)
        finally:
            atlas.stop()


def exercise_tmux(atlas, tmux, project, snapshot):
    source_socket = atlas.directory / "fixture-tmux"
    environment = atlas.env | {"TMUX": f"{source_socket},1,0"}
    atlas.env = environment
    source = [tmux, "-S", source_socket, "-f", "/dev/null"]
    checked([*source, "new-session", "-d", "-s", "fixture", "-c", project, "/bin/bash"])
    restored_socket = None
    try:
        checked([*source, "split-window", "-d", "-t", "fixture", "-c", project / "sub",
                 "/bin/bash"])
        # History has a marker in the original shell; a fresh shell must never replay it.
        checked([*source, "send-keys", "-t", "fixture:0.0",
                 "echo ORIGINAL_HISTORY_MARKER", "Enter"])
        saved = atlas.json("workspace", "attach-tmux", snapshot["id"], "fixture")
        assert saved["terminal"]["windows"][0]["panes"] == [".", "sub"], saved
        plan = atlas.json("restore", "plan", saved["id"], "--tmux")
        assert plan["plan"]["conflict"] is None, plan
        plan_id = plan["plan"]["id"]
        start = time.monotonic()
        applied = atlas.json("restore", "apply", plan_id, "--approve", plan["hash"])
        elapsed = time.monotonic() - start
        restored_socket = Path(environment["XDG_RUNTIME_DIR"]) / "devatlas" / f"tmux-{plan_id[:16]}"
        assert applied["journal"]["terminal"] == "success", applied
        created = [tmux, "-S", restored_socket]
        panes = checked([*created, "list-panes", "-t", "devatlas", "-F", "#{pane_current_path}"])
        assert set(panes.splitlines()) == {str(project), str(project / "sub")}
        text = checked([*created, "capture-pane", "-p", "-t", "devatlas:0.0"])
        assert "ORIGINAL_HISTORY_MARKER" not in text
        print(f"Lightweight Git and tmux reconstruction took {elapsed:.3f} s")
    finally:
        for socket in (source_socket, restored_socket):
            if socket and socket.exists():
                checked([tmux, "-S", socket, "kill-server"])
        atlas.env.pop("TMUX", None)


def exercise_compose(atlas, project, snapshot):
    project_id = "devatlasfixture" + uuid.uuid4().hex[:10]
    compose = ["/usr/bin/docker", "compose", "--project-name", project_id,
               "--file", project / "compose.json", "--profile", "test"]
    try:
        saved = atlas.json("workspace", "attach-compose", snapshot["id"],
                           "compose.json", project_id, "demo")
        plan = atlas.json("restore", "plan", saved["id"], "--compose")
        assert plan["plan"]["conflict"] is None, plan
        plan_id = plan["plan"]["id"]
        assert atlas.run("restore", "apply", plan_id, "--approve", plan["hash"],
                         check=False).returncode != 0
        started = time.monotonic()
        applied = atlas.json("restore", "apply", plan_id, "--approve", plan["hash"], "--approve-services")
        assert applied["journal"]["services"] == "success", applied
        launched = time.monotonic()
        eventually(lambda: atlas.json("restore", "services-ready", plan_id)["ready"], timeout=15)
        print(f"Compose start took {launched - started:.3f} s and readiness took "
              f"{time.monotonic() - launched:.3f} s after start")
        num = checked(["/usr/bin/docker", "container", "ls", "-a", "-q", "--filter",
                       f"label=com.docker.compose.project={project_id}"]).splitlines()
        assert len(num) == 1
        conflict = atlas.json("restore", "plan", saved["id"], "--compose")
        assert "existing containers" in conflict["plan"]["conflict"], conflict

        assert atlas.json("restore", "apply", plan_id, "--approve", plan["hash"],
                          "--approve-services")["journal"]["services"] == "success"
    finally:
        checked([*compose, "down", "--timeout", "1"])


if __name__ == "__main__":
    main()
