#!/usr/bin/env python3
"""Verify independent SSH grants, cross-scope denials and offline local search."""

import argparse
import base64
import hashlib
from pathlib import Path
import tempfile

from atlas_harness import Atlas, fields, string
from remote_milestone4 import agent, frame, raw_ssh, ssh_fixture


def workflow(base, bin_dir):
    first, second, third = (base / name for name in ("shared-a", "shared-b", "on-device"))
    for directory in (first, second, third):
        directory.mkdir()
        (directory / f"{directory.name}.txt").write_text("scope veranda fixture\n")
    (first / ".env").write_text("veranda secret fixture\n")
    (first / "outside.txt").symlink_to(second / "shared-b.txt")
    with Atlas(base / "remote", bin_dir, False) as remote:
        primary = remote.add(first, workspace="one")
        other = remote.add(second, workspace="two")
        for root in (primary, other):
            remote.wait(root)
            agent(remote, "share", root)
        foreign = remote.json("search", "--root", other, "veranda")["hits"][0]["id"]
        with ssh_fixture(base, remote) as (server, config, known_hosts):
            server.forced_root = primary
            def exchange(op, root, extra=b""):
                return dict(raw_ssh(config, known_hosts, frame(18), frame(op, root, extra))[1])

            result = exchange(6, primary, string(6, "veranda"))
            assert dict(fields(result[6]))[4] == b"shared-a.txt", result
            assert 6 not in exchange(6, primary, string(6, "name:outside.txt"))
            assert 6 not in exchange(6, primary, string(6, "name:.env"))
            assert exchange(1, other)[4] == b"permission_denied"
            assert exchange(6, other, string(6, "veranda"))[4] == b"permission_denied"
            assert exchange(7, primary, string(9, foreign))[4] == b"stale_revision"
            assert exchange(6, primary, string(5, "two") + string(6, "veranda"))[4] == b"permission_denied"
            assert exchange(10, primary, string(7, "../shared-b/shared-b.txt"))[4] == b"invalid_request"
            for op in (2, 3, 5, 9, 11, 12, 13, 14, 15, 16, 17):
                assert exchange(op, primary)[4] == b"unsupported"

            key = server.host_key
            fingerprint = "SHA256:" + base64.b64encode(hashlib.sha256(key.asbytes()).digest()).decode().rstrip("=")
            public = base / "host.pub"
            public.write_text(f"{key.get_name()} {key.get_base64()}\n")
            with Atlas(base / "local", bin_dir, False, DEVATLAS_SSH_CONFIG=str(config)) as local:
                local.wait(local.add(third))
                # A local enrollment cannot widen a server-side forced-command root.
                local.json("remote", "enroll", "atlas-fixture", other, public, fingerprint)
                report = local.json("search", "--remote", "veranda")
                assert report["partial"] and len(report["hits"]) == 1 and report["hits"][0]["source"] == "local"
                local.json("remote", "revoke", "atlas-fixture")
                local.json("remote", "enroll", "atlas-fixture", primary, public, fingerprint)
                report = local.json("search", "--remote", "veranda")
                assert [hit["source"] for hit in report["hits"]] == ["local", "ssh"] and not report["partial"]
                agent(remote, "unshare", primary)
                assert local.run("resolve", report["hits"][1]["id"], check=False).returncode
                agent(remote, "share", primary)
                remote.stop()
                offline = local.json("search", "--remote", "veranda")
                assert offline["partial"] and [hit["source"] for hit in offline["hits"]] == ["local"]
                assert "remote index" in offline["coverage"][1]["error"]
                default = local.json("search", "veranda")
                assert not default["partial"] and default["hits"] == offline["hits"]
    print("PASS two remote scopes, protected paths and mutation denial, revocation and local search with the remote daemon stopped")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, required=True)
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="devatlas-m4-policy-") as directory:
        workflow(Path(directory), options.bin_dir)
