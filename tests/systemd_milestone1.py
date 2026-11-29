#!/usr/bin/env python3
"""Verify a packaged user unit with isolated paths and remove its runtime link."""

import argparse
import json
import os
import re
import stat
import subprocess
import tempfile
from pathlib import Path

from atlas_harness import eventually, incident


def command(*args, **options):
    return subprocess.run(args, text=True, capture_output=True, check=True, **options).stdout


def tcp_sockets(pid):
    socket_ids = set()
    for entry in Path(f"/proc/{pid}/fd").iterdir():
        try:
            target = os.readlink(entry)
        except FileNotFoundError:
            continue
        match = re.fullmatch(r"socket:\[(\d+)\]", target)
        if match:
            socket_ids.add(match.group(1))
    tcp_inodes = set()
    for table in ("tcp", "tcp6"):
        for line in Path(f"/proc/{pid}/net/{table}").read_text().splitlines()[1:]:
            fields = line.split()
            if fields[3] == "0A":
                tcp_inodes.add(fields[9])
    return socket_ids & tcp_inodes


def verify(package):
    assert os.geteuid() != 0
    with tempfile.TemporaryDirectory(prefix="atlas-unit-") as temp:
        root = Path(temp)
        staged = root/"pkg"
        command("dpkg-deb", "-x", package, staged)
        cli = staged/"usr/bin/devatlas"
        daemon = staged/"usr/bin/devatlasd"
        sample = incident(root/"sample")
        runtime = root/"rt"
        runtime.mkdir(mode=0o700)
        environment = {
            "XDG_RUNTIME_DIR": str(runtime), "XDG_DATA_HOME": str(root/"data"),
            "XDG_CACHE_HOME": str(root/"cache"), "XDG_STATE_HOME": str(root/"state"),
            "XDG_CONFIG_HOME": str(root/"config"),
        }
        unit = f"devatlas-m1-check-{os.getpid()}.service"
        unit_file = root/unit
        shipped = (staged/"usr/lib/systemd/user/devatlas.service").read_text()
        settings = "\n".join(f'Environment="{key}={value}"' for key,value in environment.items())
        unit_file.write_text(shipped.replace("ExecStart=/usr/bin/devatlasd", f"ExecStart={daemon}")
                             .replace("[Service]\n", f"[Service]\n{settings}\n"))
        service = ("systemctl", "--user")
        env = os.environ | environment
        link = Path(os.environ["XDG_RUNTIME_DIR"])/"systemd/user"/unit
        try:
            command(*service, "link", "--runtime", unit_file)
            command(*service, "start", unit)

            def ready():
                result = subprocess.run([cli, "doctor"], env=env, capture_output=True, text=True)
                return result.returncode == 0

            eventually(ready)
            assert command(*service, "is-active", unit).strip() == "active"
            pid = int(command(*service, "show", "-p", "MainPID", "--value", unit))
            assert Path(f"/proc/{pid}").stat().st_uid == os.geteuid()
            assert not tcp_sockets(pid)
            sock = runtime/"devatlas/atlas.sock"
            assert stat.S_IMODE(sock.stat().st_mode) == 0o600
            assert stat.S_IMODE(sock.parent.stat().st_mode) == 0o700
            attached = json.loads(command(cli, "--json", "roots", "add", sample, env=env))
            assert attached["roots"]
            command(cli, "scan", "--wait", env=env)
            expected = json.loads(command(cli, "--json", "search", "--literal", "CUDA:0", env=env))["hits"]
            assert len(expected) == 1
            second = subprocess.run([daemon, "--foreground"], env=env, text=True, capture_output=True, timeout=3)
            assert second.returncode and "state lock" in second.stderr
            command(*service, "restart", unit)
            eventually(ready)
            new_pid = int(command(*service, "show", "-p", "MainPID", "--value", unit))
            assert new_pid and new_pid != pid
            command(cli, "scan", "--wait", env=env)
            actual = json.loads(command(cli, "--json", "search", "--literal", "CUDA:0", env=env))["hits"]
            assert actual == expected
            assert not tcp_sockets(new_pid)
        finally:
            subprocess.run([*service, "stop", unit], capture_output=True, check=False)
            if link.is_symlink() and link.resolve() == unit_file:
                link.unlink()
            subprocess.run([*service, "daemon-reload"], capture_output=True, check=False)
    print("PASS extracted Debian user unit start, status, restart, singleton lock, XDG permissions and zero TCP listeners")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("package", type=Path)
    verify(parser.parse_args().package)
