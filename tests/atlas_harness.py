import json
import os
import shutil
import socket
import struct
import subprocess
import time
from pathlib import Path

FIXTURE = Path(__file__).parent / "fixtures" / "incident"


def varint(value):
    encoded = bytearray()
    while value >= 128:
        encoded.append((value & 127) | 128)
        value >>= 7
    encoded.append(value)
    return bytes(encoded)


def uint(field, value):
    return varint(field << 3) + varint(value)


def string(field, value):
    encoded = value.encode()
    return varint(field << 3 | 2) + varint(len(encoded)) + encoded


def fields(message):
    position = 0

    def number():
        nonlocal position
        value = 0
        for shift in range(0, 70, 7):
            byte = message[position]
            position += 1
            value |= (byte & 127) << shift
            if byte < 128:
                return value
        raise ValueError("invalid varint")

    while position < len(message):
        tag = number()
        if tag & 7 == 0:
            yield tag >> 3, number()
        elif tag & 7 == 2:
            size = number()
            yield tag >> 3, message[position:position+size]
            position += size
        else:
            raise ValueError(f"unexpected wire encoding {tag & 7}")


def eventually(attempt, timeout=10, interval=0.03):
    started = time.monotonic()
    while time.monotonic() - started < timeout:
        value = attempt()
        if value:
            return value
        time.sleep(interval)
    raise AssertionError("state did not settle")


class Atlas:
    def __init__(self, directory, bin_dir, pipes, **limits):
        self.directory = Path(directory)
        self.directory.mkdir(exist_ok=True)
        self.bin_dir = Path(bin_dir).resolve()
        self.pipes = pipes
        self.process = None
        runtime = self.directory / "rt"
        runtime.mkdir(mode=0o700, exist_ok=True)
        self.env = os.environ | {
            "XDG_RUNTIME_DIR": str(runtime),
            "XDG_DATA_HOME": str(self.directory / "data"),
            "XDG_CACHE_HOME": str(self.directory / "cache"),
            "XDG_STATE_HOME": str(self.directory / "state"),
            "XDG_CONFIG_HOME": str(self.directory / "config"),
        } | limits
        self.socket = runtime / "devatlas" / "atlas.sock"
        self.id = 0

    @property
    def projection(self):
        return self.directory / "cache" / "devatlas" / "tantivy" / "meta.json"

    def start(self, *, wait=True, **options):
        environment = self.env | options
        if self.pipes:
            environment["DEVATLAS_TEST_STDIO"] = "1"
        self.process = subprocess.Popen(
            [self.bin_dir / "devatlasd", "--foreground"], env=environment,
            stdin=subprocess.PIPE if self.pipes else subprocess.DEVNULL,
            stdout=subprocess.PIPE if self.pipes else subprocess.DEVNULL, stderr=subprocess.PIPE,
        )
        if not wait:
            return self
        if not self.pipes:
            def online():
                if self.process.poll() is not None:
                    raise RuntimeError(self.process.stderr.read().decode())
                return self.run("doctor", check=False).returncode == 0

            eventually(online)
        self.run("doctor")
        return self

    def stop(self, hard=False):
        if self.process is None:
            return
        if self.process.poll() is None:
            if hard:
                self.process.kill()
            else:
                self.process.terminate()
        _, output = self.process.communicate(timeout=10)
        if output:
            print(output.decode(), end="")
        self.process = None

    def run(self, *args, check=True):
        env = self.env.copy()
        descriptors = ()
        if self.pipes:
            descriptors = (self.process.stdout.fileno(), self.process.stdin.fileno())
            env["DEVATLAS_TEST_CLIENT_FDS"] = ",".join(map(str, descriptors))
        result = subprocess.run(
            [self.bin_dir / "devatlas", *args], env=env, pass_fds=descriptors,
            text=True, capture_output=True, timeout=310,
        )
        if check and result.returncode != 0:
            extra = ""
            if self.process.poll() is not None:
                extra = self.process.stderr.read().decode()
            raise AssertionError(f"{args} failed: {result.stderr}{extra}")
        return result

    def json(self, *args):
        return json.loads(self.run("--json", *args).stdout)

    def add(self, directory, workspace="incident", poll=False):
        flags = ["--poll"] if poll else []
        return self.json("roots", "add", "--workspace", workspace, *flags, directory)["roots"][0]["id"]

    def wait(self, root, timeout=30):
        def complete():
            description = next(item for item in self.json("roots", "list")["roots"] if item["id"] == root)
            if description["job"] != "succeeded":
                return None
            status = self.json("status")
            return status if status["pending"] == 0 and not status.get("rebuilding") else None

        return eventually(complete, timeout)

    def raw(self, operation, payload=b"", major=1):
        self.id += 1
        data = uint(1, major) + uint(3, self.id) + uint(4, operation) + payload
        frame = struct.pack("!I", len(data)) + data

        def read(stream):
            size = struct.unpack("!I", stream.read(4))[0]
            return list(fields(stream.read(size)))

        if self.pipes:
            self.process.stdin.write(frame)
            self.process.stdin.flush()
            return read(self.process.stdout)
        with socket.socket(socket.AF_UNIX) as transport:
            transport.settimeout(5)
            transport.connect(str(self.socket))
            transport.sendall(frame)
            with transport.makefile("rb") as stream:
                return read(stream)

    def __enter__(self):
        return self.start()

    def __exit__(self, *_):
        self.stop()


def incident(destination):
    shutil.copytree(FIXTURE, destination)
    subprocess.run(["git", "init", "-q", destination], check=True)
    for relative in (".env", "credentials.json", "private/data.txt", "local-cache/ignored.txt",
                     "src/ignored.ignored", ".git/secret.txt"):
        path = destination / relative
        path.parent.mkdir(exist_ok=True)
        path.write_text("synthetic-hidden-marker\n")
    return destination
