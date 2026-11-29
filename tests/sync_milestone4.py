#!/usr/bin/env python3
"""Verify signed multi-device epochs and encrypted recovery in a local session."""

import argparse
import json
import os
from pathlib import Path
import stat
import subprocess
import tempfile

from atlas_harness import Atlas


def test_sync(base, executable, secret_tool, workspace):
    tools = base / "tools"
    tools.mkdir()
    (tools / "secret-tool").symlink_to(secret_tool)
    env = os.environ.copy()
    env.pop("GNOME_KEYRING_CONTROL", None)
    env.pop("SSH_AUTH_SOCK", None)
    for attr, name in (("XDG_RUNTIME_DIR", "keyring-runtime"), ("XDG_DATA_HOME", "keyring-data"),
                       ("XDG_CONFIG_HOME", "keyring-config")):
        folder = base / name
        folder.mkdir(mode=0o700)
        env[attr] = str(folder)
    env["DEVATLAS_TEST_TOOL_DIR"] = str(tools)
    subprocess.run(["gnome-keyring-daemon", "--unlock", "--components=secrets"], env=env,
                   input=b"collection-fixture-password", check=True, capture_output=True, timeout=10)

    def device(name):
        config = env.copy()
        for attr, folder in (("XDG_RUNTIME_DIR", "runtime"), ("XDG_DATA_HOME", "data"),
                             ("XDG_CACHE_HOME", "cache"), ("XDG_STATE_HOME", "state"),
                             ("XDG_CONFIG_HOME", "config")):
            path = base / name / folder
            path.mkdir(mode=0o700, parents=True)
            config[attr] = str(path)

        def cli(*args, body=None, error=False, raw=False):
            result = subprocess.run([executable, "sync", *args], env=config, input=body, check=False,
                                    capture_output=True, timeout=20)
            assert result.returncode == int(error), result.stderr.decode()
            if error:
                assert not result.stdout
                return result.stderr.decode()
            return result.stdout if raw else json.loads(result.stdout)

        return cli, config

    def wire(value):
        return json.dumps(value).encode()

    (alice, alice_env), (bob, _), (recovery, recovery_env) = map(device, ("alice", "bob", "recovery"))
    author, other = alice("device", "init"), bob("device", "init")
    assert author["id"] != other["id"]
    genesis = alice("membership", "create")
    collection = genesis["epochs"][0]["body"]["collection"]
    pin = author["fingerprint"]
    assert pin == genesis["fingerprint"]
    assert "fingerprint" in alice("membership", "enroll", collection, "not-verified", body=wire(other["public"]), error=True)
    second = alice("membership", "enroll", collection, other["fingerprint"], body=wire(other["public"]))
    assert bob("membership", "accept", pin, body=wire(second))["epoch"] == 2
    assert bob("membership", "accept", "f" * 64, body=wire(second), error=True)
    assert "stale" in alice("membership", "accept", pin, body=wire(genesis), error=True)
    damaged = json.loads(wire(second))
    damaged["epochs"][1]["body"]["wraps"][other["id"]] = "A" * 107
    assert bob("membership", "accept", pin, body=wire(damaged), error=True)

    object_id, revision = "ab" * 16, "cd" * 16
    message = b"scope-fixture-confidential-body"
    sealed = alice("seal", collection, object_id, revision, body=message)
    assert message not in wire(sealed)
    assert bob("open", collection, body=wire(sealed), raw=True) == message
    assert alice("seal", collection, object_id, revision, body=message)["ciphertext"] != sealed["ciphertext"]
    changed = json.loads(wire(sealed))
    changed["header"]["revision"] = "ef" * 16
    assert bob("open", collection, body=wire(changed), error=True)
    changed = json.loads(wire(sealed))
    changed["ciphertext"] = ("A" if sealed["ciphertext"][0] != "A" else "B") + sealed["ciphertext"][1:]
    assert bob("open", collection, body=wire(changed), error=True)

    third = alice("membership", "revoke", collection, other["id"])
    assert third["epochs"][-1]["body"]["epoch"] == 3
    assert bob("membership", "accept", pin, body=wire(third), error=True)
    latest = alice("seal", collection, object_id, "ef" * 16, revision, body=b"epoch-3")
    assert bob("open", collection, body=wire(latest), error=True)
    assert bob("open", collection, body=wire(sealed), raw=True) == message

    export = base / "recovery.json"
    key = alice("recovery", "export", export)["recovery_key"].encode()
    assert key not in export.read_bytes() and stat.S_IMODE(export.stat().st_mode) == 0o600
    assert recovery("recovery", "import", export, body=b"A" * 43, error=True)
    assert recovery("recovery", "import", export, body=key)["fingerprint"] == pin
    assert recovery("recovery", "import", export, body=key, error=True)
    assert recovery("membership", "accept", pin, body=wire(third))["epoch"] == 3
    assert recovery("open", collection, body=wire(latest), raw=True) == b"epoch-3"
    assert recovery("open", collection, body=wire(sealed), raw=True) == message
    print("PASS fingerprint pairing, signed history, encrypted object and epoch validation, key rotation and empty-install recovery")
    if workspace:
        test_workspace(base, executable, alice_env, recovery_env, collection, recovery)


def test_workspace(base, executable, sender, receiver, collection, recovered_device):
    source, target = base / "source-worktree", base / "different-target"
    source.mkdir()

    def git(path, *args):
        return subprocess.check_output(["git", "-C", path, *args], text=True, stderr=subprocess.STDOUT).strip()

    git(source, "init", "-q", "-b", "main")
    (source / "source.rs").write_text("RAW_PRIVATE_SOURCE_MARKER\n")
    (source / ".gitignore").write_text("/.env\n/private.log\n/preview.png\n")
    (source / ".env").write_text("RAW_CREDENTIAL_MARKER\n")
    (source / "private.log").write_text("RAW_PRIVATE_LOG_MARKER\n")
    (source / "preview.png").write_bytes(b"RAW_PRIVATE_SCREENSHOT_MARKER")
    git(source, "add", "source.rs", ".gitignore")
    git(source, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", "commit", "-qm", "old")
    logical = "aa" * 16
    with Atlas(base / "sender-service", executable.parent, False, **sender) as first:
        source_root = first.add(source)
        first.wait(source_root)
        old = first.json("workspace", "capture", source_root, "Earlier version")
        (source / "source.rs").write_text("RAW_PRIVATE_SOURCE_MARKER_CURRENT\n")
        git(source, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", "commit", "-qam", "new")
        new = first.json("workspace", "capture", source_root, "Current version")
        git(base, "clone", "-q", source, target)

        def seal(snapshot):
            args = (source_root, logical)
            digest = first.json("backup", "preview", *args, "--snapshot", snapshot["id"])["selection_digest"]
            assert first.run("backup", "seal", *args, collection, snapshot["id"], "--approve", "bad", check=False).returncode
            encoded = first.run("backup", "seal", *args, collection, snapshot["id"], "--approve", digest).stdout.encode()
            assert snapshot["label"].encode() not in encoded
            payload = recovered_device("open", collection, body=encoded, raw=True)
            assert b"RAW_" not in payload and str(source).encode() not in payload and source_root.encode() not in payload
            return encoded

        previous_packet, packet = map(seal, (old, new))
    with Atlas(base / "receiver-service", executable.parent, False, **receiver) as second:
        target_root = second.add(target)
        second.wait(target_root)

        def recover(body, changed=logical, extra=(), successful=True):
            result = subprocess.run([executable, "backup", "recover", target_root, changed, collection, *extra],
                                    env=receiver, input=body, capture_output=True, timeout=10)
            assert (result.returncode == 0) == successful, result.stderr.decode()
            return json.loads(result.stdout)["snapshot"] if successful else result.stderr.decode()

        assert recover(packet[: len(packet) // 2], successful=False)
        assert "quota" in recover(packet, extra=("--max-bytes", "40"), successful=False)
        assert "mapping" in recover(packet, "bb" * 16, successful=False)
        assert second.json("workspace", "list", target_root) == []
        prior, latest = map(recover, (previous_packet, packet))
        assert recover(packet)["id"] == latest["id"]
        assert len(second.json("workspace", "list", target_root)) == 2
        assert prior["root"] == latest["root"] == target_root
        old_plan = second.json("restore", "plan", prior["id"], "--fresh", "earlier-copy")
        assert old_plan["plan"]["checkout"]["desired_oid"] == old["repository"]["oid"], old_plan
        assert not (target / "earlier-copy").exists()
        assert second.json("restore", "apply", old_plan["plan"]["id"], "--approve", old_plan["hash"])["journal"]["state"] == "success"
        assert git(target / "earlier-copy", "rev-parse", "HEAD") == old["repository"]["oid"]
        latest_plan = second.json("restore", "plan", latest["id"], "--fresh", "current-copy")
        assert latest_plan["plan"]["checkout"]["desired_oid"] == new["repository"]["oid"]
    print("PASS approved snapshot sealing, interrupted and over-quota recovery denial, idempotent version import and M3 preview/apply on a mapped clone")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--secret-tool", type=Path, default=Path("/usr/bin/secret-tool"))
    parser.add_argument("--workspace", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="devatlas-sync-crypto-") as folder:
        test_sync(Path(folder), args.bin_dir.resolve() / "devatlas", args.secret_tool.resolve(), args.workspace)
