#!/usr/bin/env python3
"""Exercise the packaged protocol entry point with OpenSSH and a disposable SSH server."""

import argparse
import base64
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import secrets
import socketserver
import struct
import subprocess
import tempfile
import threading
import time

import paramiko

from atlas_harness import Atlas, eventually, fields, string, uint


class Identity(paramiko.ServerInterface):
    def __init__(self, public_key):
        self.public_key = public_key
        self.exec = threading.Event()

    def check_auth_publickey(self, username, key):
        if username == "atlasfixture" and key == self.public_key:
            return paramiko.AUTH_SUCCESSFUL
        return paramiko.AUTH_FAILED

    def get_allowed_auths(self, username):
        return "publickey"

    def check_channel_request(self, kind, channel_id):
        if kind == "session":
            return paramiko.OPEN_SUCCEEDED
        return paramiko.OPEN_FAILED_ADMINISTRATIVELY_PROHIBITED

    def check_channel_exec_request(self, channel, command):
        if command != b"/usr/bin/devatlas-remote serve --stdio":
            return False
        self.exec.set()
        return True


class Handler(socketserver.BaseRequestHandler):
    def handle(self):
        transport = paramiko.Transport(self.request)
        try:
            transport.add_server_key(self.server.host_key)
            identity = Identity(self.server.public_key)
            transport.start_server(server=identity)
            channel = transport.accept(5)
            if not channel or not identity.exec.wait(5):
                return
            if self.server.pause:
                self.server.accepted.set()
                while transport.is_active():
                    time.sleep(0.02)
                self.server.disconnected.set()
                return
            channel.settimeout(10)
            command = [self.server.atlas.bin_dir / "devatlas-remote", "serve", "--stdio"]
            if self.server.forced_root:
                command.extend(("--root", self.server.forced_root))
            with subprocess.Popen(
                command,
                env=self.server.atlas.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                bufsize=0,
            ) as agent:
                def forward():
                    try:
                        while chunk := channel.recv(65536):
                            agent.stdin.write(chunk)
                    except (EOFError, OSError):
                        pass
                    finally:
                        agent.stdin.close()

                worker = threading.Thread(target=forward, daemon=True)
                worker.start()
                try:
                    while chunk := os.read(agent.stdout.fileno(), 65536):
                        channel.sendall(chunk)
                    channel.send_exit_status(agent.wait(timeout=5))
                finally:
                    channel.close()
                    worker.join(timeout=5)
        except (EOFError, OSError, paramiko.SSHException):
            pass
        finally:
            transport.close()


class FixtureServer(socketserver.ThreadingTCPServer):
    daemon_threads = True


@contextmanager
def ssh_fixture(base, atlas):
    key_file = base / "identity"
    subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", key_file], check=True)
    public_key = paramiko.Ed25519Key.from_private_key_file(str(key_file))
    with FixtureServer(("127.0.0.1", 0), Handler) as server:
        server.atlas = atlas
        server.host_key = paramiko.RSAKey.generate(2048)
        server.public_key = public_key
        server.pause = False
        server.forced_root = None
        server.accepted = threading.Event()
        server.disconnected = threading.Event()
        known_hosts = base / "known_hosts"
        known_hosts.write_text(f"atlas-fixture {server.host_key.get_name()} {server.host_key.get_base64()}\n")
        config = base / "ssh_config"
        config.write_text(f"Host atlas-fixture\n    HostName 127.0.0.1\n"
                          f"    Port {server.server_address[1]}\n    User atlasfixture\n"
                          f'    IdentityFile "{key_file}"\n    IdentitiesOnly yes\n')
        listener = threading.Thread(target=server.serve_forever, daemon=True)
        listener.start()
        try:
            yield server, config, known_hosts
        finally:
            server.shutdown()
            listener.join(timeout=5)


def frame(operation, scope="", extra=b"", major=1):
    request_id = secrets.randbits(60) + 1
    data = uint(1, major) + uint(2, 1) + uint(3, request_id) + uint(4, operation)
    if scope:
        data += string(8, scope)
    data += extra
    return struct.pack("!I", len(data)) + data


def responses(data):
    while data:
        size = struct.unpack("!I", data[:4])[0]
        yield list(fields(data[4:4 + size]))
        data = data[4 + size:]


def agent(atlas, *args):
    subprocess.run([atlas.bin_dir / "devatlas-remote", *args], env=atlas.env, check=True)


def raw_ssh(config, known_hosts, *frames):
    process = subprocess.run(
        ["ssh", "-F", config, "-o", "HostKeyAlias=atlas-fixture", "-o", "BatchMode=yes",
         "-o", "StrictHostKeyChecking=yes", "-o", f"UserKnownHostsFile={known_hosts}",
         "-o", "GlobalKnownHostsFile=none", "atlas-fixture", "/usr/bin/devatlas-remote",
         "serve", "--stdio"],
        input=b"".join(frames), capture_output=True, check=True, timeout=12,
    )
    return list(responses(process.stdout))


def test_agent(base, remote):
    source = base / "shared"
    source.mkdir()
    (source / "remote.txt").write_text("shared lighthouse fixture\n")
    root = remote.add(source)
    remote.wait(root)
    agent(remote, "share", root)
    with ssh_fixture(base, remote) as (_, config, known_hosts):
        hello, status = raw_ssh(config, known_hosts, frame(18), frame(1, root))
        assert dict(hello)[30] == 7 and dict(hello)[13] == 20
        assert dict(fields(dict(status)[7]))[1].decode() == root
        _, search = raw_ssh(config, known_hosts, frame(18), frame(6, root, string(6, "lighthouse")))
        hit = dict(fields(dict(search)[6]))
        assert hit[4] == b"remote.txt" and b"lighthouse" in hit[9]
        _, resolved = raw_ssh(config, known_hosts, frame(18), frame(8, root, string(9, hit[1].decode())))
        assert dict(fields(dict(resolved)[6]))[4] == b"remote.txt"
        [old] = raw_ssh(config, known_hosts, frame(18, major=2))
        assert dict(old)[4] == b"unsupported"
        _, denied = raw_ssh(config, known_hosts, frame(18), frame(3, root))
        assert dict(denied)[4] == b"unsupported"
        agent(remote, "unshare", root)
        _, denied = raw_ssh(config, known_hosts, frame(18), frame(1, root))
        assert dict(denied)[4] == b"permission_denied"
    print("PASS OpenSSH negotiation, scoped root status, search and resolve, mutation denial and server revocation")


def test_enrollment(base, remote):
    base.mkdir()
    source = base / "shared"
    source.mkdir()
    (source / "pin.txt").write_text("enrolled host fixture\n")
    scope = remote.add(source)
    remote.wait(scope)
    agent(remote, "share", scope)
    with ssh_fixture(base, remote) as (server, config, _):
        key = server.host_key
        pub = base / "host.pub"
        pub.write_text(f"{key.get_name()} {key.get_base64()}\n")
        fingerprint = "SHA256:" + base64.b64encode(hashlib.sha256(key.asbytes()).digest()).decode().rstrip("=")
        local = Atlas(base / "local client", remote.bin_dir, False, DEVATLAS_SSH_CONFIG=str(config))
        assert local.run("remote", "enroll", "atlas-fixture", scope, pub, "SHA256:wrong", check=False).returncode
        assert local.json("remote", "list") == []
        assert local.json("remote", "enroll", "atlas-fixture", scope, pub, fingerprint)["root"] == scope
        assert local.run("remote", "enroll", "atlas-fixture", scope, pub, fingerprint, check=False).returncode
        assert local.json("remote", "list")[0]["fingerprint"] == fingerprint
        status = local.json("remote", "status", "atlas-fixture")
        assert status["host"]["root"] == scope and status["latency_ms"] < 6000
        server.host_key = paramiko.RSAKey.generate(2048)
        changed = local.run("remote", "status", "atlas-fixture", check=False)
        assert changed.returncode and "host key verification failed" in changed.stderr, changed.stderr
        server.host_key = key
        settings = config.read_text()
        config.write_text("UnexpectedOption fail\n")
        assert local.run("remote", "status", "atlas-fixture", check=False).returncode
        config.write_text(settings)
        assert local.json("remote", "revoke", "atlas-fixture")["revoked"] == "atlas-fixture"
        assert local.json("remote", "list") == []
        assert local.run("remote", "status", "atlas-fixture", check=False).returncode
    print("PASS pinned host enrollment, identity authentication, changed-key and invalid-configuration denial, and local revocation")


def test_federation(base, remote, xvfb):
    base.mkdir()
    source = base / "shared"
    source.mkdir()
    for i in range(2):
        (source / f"remote-{i}.txt").write_text("federated cupola fixture\n")
    root = remote.add(source)
    remote.wait(root)
    agent(remote, "share", root)
    with ssh_fixture(base, remote) as (server, config, _):
        key = server.host_key
        pub = base / "host.pub"
        pub.write_text(f"{key.get_name()} {key.get_base64()}\n")
        fingerprint = "SHA256:" + base64.b64encode(hashlib.sha256(key.asbytes()).digest()).decode().rstrip("=")
        source = base / "on-device"
        source.mkdir()
        for i in range(2):
            (source / f"local-{i}.txt").write_text("federated cupola fixture\n")
        with Atlas(base / "local", remote.bin_dir, False, DEVATLAS_SSH_CONFIG=str(config)) as local:
            local.wait(local.add(source))
            local.json("remote", "enroll", "atlas-fixture", root, pub, fingerprint)
            one = local.json("search", "--remote", "--limit", "1", "cupola")
            assert [hit["source"] for hit in one["hits"]] == ["local", "ssh"], one
            assert not one["partial"] and one["cursor"], one
            assert all(item["state"] == "searched" and item["latency_ms"] < 3000 for item in one["coverage"])
            remote_hit = one["hits"][1]
            assert remote_hit["host"] == "atlas-fixture"
            resolved = local.json("resolve", remote_hit["id"])["hits"][0]
            assert resolved["path"] == remote_hit["path"] and not resolved["snippet"]
            excerpt = local.json("hit", remote_hit["id"])["hits"][0]
            assert excerpt["path"] == resolved["path"] and "cupola" in excerpt["snippet"]
            two = local.json("search", "--remote", "--limit", "1", "--cursor", one["cursor"], "cupola")
            assert [hit["source"] for hit in two["hits"]] == ["local", "ssh"], two
            assert {hit["id"] for hit in one["hits"]}.isdisjoint(hit["id"] for hit in two["hits"])
            assert not two["cursor"], two
            assert local.run("search", "--remote", "--limit", "1", "--cursor", one["cursor"], "changed",
                             check=False).returncode
            if xvfb:
                test_desktop(local, xvfb)
            server.pause = True
            timeout = local.json("search", "--remote", "--deadline-ms", "950", "cupola")
            assert timeout["partial"] and all(hit["source"] == "local" for hit in timeout["hits"]), timeout
            assert {item["state"] for item in timeout["coverage"]} == {"searched", "timeout"}, timeout
            assert server.disconnected.wait(3), "timed-out SSH process survived its deadline"
            server.accepted.clear()
            server.disconnected.clear()
            with subprocess.Popen([local.bin_dir / "devatlas", "search", "--remote", "--deadline-ms", "6000", "cupola"],
                                  env=local.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as process:
                try:
                    assert server.accepted.wait(4), "SSH session was never started"
                    process.terminate()
                    process.communicate(timeout=3)
                    assert server.disconnected.wait(2), "cancelled search left the SSH channel open"
                finally:
                    if process.poll() is None:
                        process.kill()
    print("PASS federated local/SSH ranking, pagination, scoped activation, timeout and cancellation")


def test_desktop(local, xvfb):
    from editor_live_milestone3 import virtual_display

    with virtual_display(xvfb) as display, tempfile.TemporaryFile(mode="w+") as log:
        trace = local.directory / "desktop-dispatch.jsonl"
        wrapper = local.directory / "trace-cli"
        wrapper.write_text("#!/usr/bin/python3\nimport json, os, sys\n"
                           "with open(os.environ['DEVATLAS_FIXTURE_TRACE'], 'a') as trace:\n"
                           "    trace.write(json.dumps(sys.argv[1:]) + '\\n')\n"
                           "os.execv(os.environ['DEVATLAS_FIXTURE_CLI'], sys.argv)\n")
        wrapper.chmod(0o700)
        env = local.env | {"DISPLAY": display, "GDK_BACKEND": "x11", "GSK_RENDERER": "cairo",
                           "GSETTINGS_BACKEND": "memory", "GTK_A11Y": "none", "GIO_USE_VFS": "local",
                           "GTK_USE_PORTAL": "0", "DEVATLAS_CLI": str(wrapper),
                           "DEVATLAS_FIXTURE_TRACE": str(trace),
                           "DEVATLAS_FIXTURE_CLI": str(local.bin_dir / "devatlas")}
        app = Path(__file__).resolve().parents[1] / "desktop/devatlas-desktop"
        gui = subprocess.Popen([app, "--query", "cupola"], env=env, stdout=log, stderr=log)

        def xdo(*args, check=True):
            return subprocess.run(["xdotool", *args], env=env, capture_output=True,
                                  check=check, timeout=4, text=True).stdout.strip()

        def calls():
            if trace.exists():
                return [json.loads(line) for line in trace.read_text().splitlines() if line.endswith("]")]
            return []

        try:
            window = eventually(lambda: xdo("search", "--onlyvisible", "--name", "^DevAtlas$", check=False),
                                timeout=45, interval=0.15).splitlines()[-1]
            xdo("windowfocus", window)
            eventually(lambda: any(args[1] == "search" for args in calls()))
            assert not any("--remote" in args for args in calls()), "remote search was enabled before opt-in"
            xdo("key", "ctrl+k", "Tab", "Tab", "Tab", "Tab", "space")
            eventually(lambda: any(args[1] == "search" and "--remote" in args for args in calls()))
            time.sleep(1)
            xdo("key", "ctrl+k", "Return", "Down", "Return")
            eventually(lambda: any(args[1] == "hit" and args[2].startswith("ssh:atlas-fixture:") for args in calls()))
        except AssertionError as error:
            log.seek(0)
            raise AssertionError(f"{error}\nGTK log:\n{log.read()}\nDesktop calls: {calls()}") from error
        finally:
            if gui.poll() is None:
                gui.terminate()
            gui.wait(timeout=5)
            log.seek(0)
            output = log.read()
            assert "JS ERROR" not in output and "Gjs-CRITICAL" not in output, output
    print("PASS native GTK opt-in, remote results and bounded activation under private Xvfb")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--xvfb", type=Path, help="also verify GTK on this private Xvfb under dbus-run-session")
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="devatlas-m4-") as directory:
        base = Path(directory)
        with Atlas(base / "remote", options.bin_dir, False) as remote:
            test_agent(base, remote)
            test_enrollment(base / "enrollment", remote)
            test_federation(base / "federation", remote, options.xvfb)
