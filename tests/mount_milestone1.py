#!/usr/bin/env python3
"""Exercise remote polling and unmount handling on a real unprivileged SSHFS mount."""

import argparse
import os
import subprocess
import tempfile
from pathlib import Path

from atlas_harness import Atlas, eventually


def test_mount(bin_dir, sshfs, sftp):
    with tempfile.TemporaryDirectory(prefix="atlas-mount-") as directory:
        base = Path(directory)
        tree = base/"tree"
        tree.mkdir()
        source, mounted = tree/"source", tree/"mounted"
        source.mkdir()
        mounted.mkdir()
        (source/"existing.txt").write_text("remote existing content")
        client_to_server = os.pipe()
        server_to_client = os.pipe()
        server = subprocess.Popen([sftp, "-d", source], stdin=client_to_server[0],
                                  stdout=server_to_client[1], stderr=subprocess.PIPE)
        client = subprocess.Popen([sshfs, "-f", "-o", "slave,cache=no",
                                   f"localhost:{source}", mounted], stdin=server_to_client[0],
                                  stdout=client_to_server[1], stderr=subprocess.PIPE)
        for fd in (*client_to_server, *server_to_client):
            os.close(fd)

        def ready():
            if client.poll() is not None:
                raise RuntimeError(client.stderr.read().decode())
            return os.path.ismount(mounted)

        try:
            eventually(ready)
            assert (mounted/"existing.txt").read_text() == "remote existing content"
            with Atlas(base/"service", bin_dir, False, DEVATLAS_POLL_SECONDS="1") as atlas:
                # First prove that an in-scope parent crawl leaves the nested mount alone.
                host_root = atlas.add(tree, workspace="host")
                atlas.wait(host_root)
                hits = atlas.json("search", "--workspace", "host", "name:existing.txt")["hits"]
                assert [hit["path"] for hit in hits] == [str(source/"existing.txt")]
                atlas.run("roots", "remove", host_root)
                eventually(lambda: not atlas.json("roots", "list")["roots"])

                root = atlas.add(mounted, workspace="remote", poll=True)
                status = atlas.wait(root)
                assert status["roots"][0]["coverage"] == "polling"
                assert status["roots"][0]["watched"] == 0
                original = atlas.json("search", "--literal", "remote existing content")["hits"]
                assert len(original) == 1
                # The other side creates a file through its local path. DevAtlas polls
                # the SSHFS view without relying on an inotify event from the remote host.
                (source/"new.txt").write_text("appeared on SFTP endpoint")
                eventually(lambda: atlas.json("search", "--literal", "appeared on SFTP endpoint")["hits"])
                subprocess.run(["fusermount3", "-u", mounted], check=True)
                eventually(lambda: atlas.json("status")["roots"][0]["coverage"] == "unavailable")
                after = atlas.json("status")
                assert after["files"] == 2
                assert not atlas.json("search", "--literal", "remote existing content")["hits"]
                assert atlas.run("resolve", original[0]["id"], check=False).returncode != 0
        finally:
            if os.path.ismount(mounted):
                subprocess.run(["fusermount3", "-u", mounted], check=True)
            for process in (client, server):
                if process.poll() is None:
                    process.terminate()
                process.communicate(timeout=5)
    print("PASS SSHFS poll-based reconciliation, mount-boundary enforcement and stale catalog retention after real unmount")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--sshfs", type=Path, required=True)
    parser.add_argument("--sftp", type=Path, required=True)
    args = parser.parse_args()
    test_mount(args.bin_dir, args.sshfs, args.sftp)
