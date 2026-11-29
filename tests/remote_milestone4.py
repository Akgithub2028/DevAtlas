#!/usr/bin/env python3
"""Exercise the packaged protocol entry point with OpenSSH and a disposable SSH server."""

import argparse
import base64
from contextlib import contextmanager
import hashlib
import os
from pathlib import Path
import secrets
import socketserver
import struct
import subprocess
import tempfile
import threading

import paramiko

from atlas_harness import Atlas, fields, string, uint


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
            channel.settimeout(10)
            with subprocess.Popen(
                [self.server.atlas.bin_dir / "devatlas-remote", "serve", "--stdio"],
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


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, required=True)
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="devatlas-m4-") as directory:
        base = Path(directory)
        with Atlas(base / "remote", options.bin_dir, False) as remote:
            test_agent(base, remote)
            test_enrollment(base / "enrollment", remote)
