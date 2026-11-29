#!/usr/bin/env python3
import argparse
import os
import signal
import socket
import struct
import time
import sqlite3
import stat
import tempfile
from pathlib import Path

from atlas_harness import Atlas, eventually, incident


def result(atlas, *args):
    return atlas.json("search", *args)["hits"]


def smoke(base, args):
    repo = incident(base/"repo")
    elsewhere = base/"elsewhere"
    elsewhere.mkdir()
    outside = elsewhere/"outside.txt"
    outside.write_text("synthetic-outside-marker\n")
    (repo/"link.txt").symlink_to(outside)
    os.mkfifo(repo/"not-a-file.txt")
    bpath = os.fsencode(repo) + b"/invalid-\xff.txt"
    with open(bpath, "wb") as target:
        target.write(b"non-UTF8 file name marker\n")
    with Atlas(base/"service", args.bin_dir, args.pipes) as atlas:
        if not args.pipes:
            assert stat.S_IMODE(atlas.socket.stat().st_mode) == 0o600
            assert stat.S_IMODE(atlas.socket.parent.stat().st_mode) == 0o700
        root = atlas.add(repo)
        status = atlas.wait(root)
        assert status["files"] >= 8 and status["pending"] == 0, status
        assert status["bytes"] < status["limit"]
        assert atlas.run("roots", "add", repo/"src", check=False).returncode != 0
        assert dict(atlas.raw(1, major=99))[4] == b"unsupported"
        assert not result(atlas, "--literal", "synthetic-hidden-marker")
        assert not result(atlas, "--literal", "synthetic-outside-marker")
        assert not result(atlas, "name:not-a-file.txt")
        assert bytes.fromhex(result(atlas, "name:invalid-�.txt")[0]["path_bytes"]) == bpath
        assert result(atlas, 'project:incident path:src ext:py kind:code "inference failed"')
        assert result(atlas, "kind:code after:2000-02-29 before:2260-01-01")
        assert atlas.run("search", "after:2001-02-29", check=False).returncode != 0
        assert atlas.run("search", "--regex", "[", check=False).returncode != 0
        literal = result(atlas, "--literal", "CUDA:0")
        assert len(literal) == 1 and literal[0]["line"] == 2
        assert not result(atlas, "--literal", "cuda:0")
        assert result(atlas, "--literal", "--case", "fold", "cuda:0")
        assert result(atlas, "--regex", "fp(16|32)")
        hit = literal[0]
        assert atlas.json("resolve", hit["id"])["hits"][0]["line"] == 2
        assert atlas.run("hit", "--workspace", "other", hit["id"], check=False).returncode != 0
        assert not result(atlas, "--root", "unknown", "kind:code")

        # Identical result pages never repeat or skip entries at a boundary.
        query = ["search", "--literal", "--limit", "1", "CUDA out of memory"]
        first = atlas.json(*query)
        assert first["cursor"]
        second = atlas.json(*query, "--cursor", first["cursor"])
        assert second["hits"][0]["id"] != first["hits"][0]["id"]

        # Multiline literal and regex search cross the catalog's chunk boundaries.
        (repo/"long.txt").write_text("x"*8190 + "ab\ncd-unique\n")
        eventually(lambda: result(atlas, "--literal", "ab\ncd-unique"))
        assert result(atlas, "--regex", r"ab\ncd-unique")
        assert atlas.run(*query, "--cursor", first["cursor"], check=False).returncode != 0

        source = repo/"src"/"benchmark_inference.py"
        renamed = source.with_name("renamed.py")
        source.rename(renamed)
        new_hit = eventually(lambda: result(atlas, "--literal", "CUDA:0"))[0]
        assert new_hit["path"] == str(renamed) and new_hit["id"].split(".")[0] == hit["id"].split(".")[0]
        assert atlas.run("hit", hit["id"], check=False).returncode != 0
        renamed.chmod(0)
        assert not result(atlas, "--literal", "CUDA:0")
        renamed.chmod(0o644)
        eventually(lambda: result(atlas, "--literal", "CUDA:0"))
        (repo/".devatlasignore").write_text("private/\nsrc/\n")
        assert not result(atlas, "--literal", "CUDA:0")
        atlas.wait(root)
        (repo/".devatlasignore").write_text("private/\n")
        eventually(lambda: result(atlas, "--literal", "CUDA:0"))

        renamed.unlink()
        renamed.symlink_to(outside)
        assert not result(atlas, "--literal", "synthetic-outside-marker")
        assert not result(atlas, "--literal", "CUDA:0")
        moved = repo.with_name("offline")
        repo.rename(moved)
        assert not result(atlas, "--literal", "CUDA out of memory")
        eventually(lambda: atlas.json("roots", "list")["roots"][0]["coverage"] == "unavailable")
        repo.mkdir()
        (repo/"replacement.txt").write_text("unauthorized replacement marker")
        assert not result(atlas, "--literal", "unauthorized replacement marker")
        (repo/"replacement.txt").unlink()
        repo.rmdir()
        moved.rename(repo)
        eventually(lambda: result(atlas, "--literal", "CUDA out of memory"), timeout=12)
        atlas.run("roots", "remove", root)
        assert not result(atlas, "--literal", "CUDA out of memory")
        assert (repo/"logs"/"inference.log").exists()
        eventually(lambda: not atlas.json("roots", "list")["roots"])
    print("PASS scope, protected paths, byte-safe paths, stable pages, regex/literal, watch changes and unavailable roots")


def recovery(base, args):
    repo = incident(base/"recover")
    atlas = Atlas(base/"recovery", args.bin_dir, args.pipes)
    try:
        atlas.start()
        root = atlas.add(repo)
        atlas.wait(root)
        atlas.stop(hard=True)
        old_generation = None
        points = ["catalog_before_commit", "catalog_after_commit", "projection_before_commit",
                  "projection_after_commit"] if args.faults or args.pipes else []
        for index, point in enumerate(points):
            target = repo/f"new-{index}.txt"
            token = f"unique-recovery-value-{index}"
            target.write_text(token + "\n")
            atlas.start(wait=False, DEVATLAS_TEST_CRASH=point)
            assert atlas.process.wait(timeout=10) == -9, point
            atlas.stop()
            if point == "catalog_before_commit":
                db_path = atlas.directory/"data"/"devatlas"/"catalog.sqlite"
                with sqlite3.connect(db_path) as connection:
                    leases = connection.execute("SELECT path,state FROM extraction_jobs").fetchall()
                assert (os.fsencode(target.name), "leased") in leases, leases
            atlas.start()
            status = atlas.wait(root)
            assert status["extraction_pending"] == 0
            old_generation = status["generation"]
            assert len(result(atlas, "--literal", token)) == 1, point
            atlas.stop()
        if old_generation is None:
            atlas.start()
            old_generation = atlas.wait(root)["generation"]
            atlas.stop()
        for suffix in ("-wal", "-shm"):
            atlas.projection.with_name(atlas.projection.name+suffix).unlink(missing_ok=True)
        atlas.projection.write_bytes(b"intentional corruption in disposable test projection")
        atlas.start()
        status = atlas.wait(root)
        assert status["generation"] != old_generation
        assert len(result(atlas, "--literal", "CUDA out of memory")) == 2
    finally:
        atlas.stop()
    print(f"PASS restart, corrupt projection rebuild and {len(points)} transactional kill checkpoints")


def quota_and_poll(base, args):
    repo = base/"quota-source"
    repo.mkdir()
    (repo/"readable.txt").write_text("quota and polling example")
    with Atlas(base/"quota", args.bin_dir, args.pipes, DEVATLAS_INDEX_BYTES="16000000",
               DEVATLAS_MAX_WATCHES="0", DEVATLAS_POLL_SECONDS="1") as atlas:
        root = atlas.add(repo)
        status = atlas.wait(root)
        assert status["roots"][0]["coverage"] == "polling"
        filler = atlas.projection.parent/"temporary-quota-fixture"
        with filler.open("wb") as target:
            os.posix_fallocate(target.fileno(), 0, 7_000_000)
        (repo/"pending.txt").write_text("deferred content marker")
        atlas.run("scan", "--root", root)
        eventually(lambda: atlas.json("status")["roots"][0]["coverage"] == "quota")
        assert not result(atlas, "--literal", "deferred content marker")
        filler.unlink()
        eventually(lambda: result(atlas, "--literal", "deferred content marker"))
        assert (repo/"readable.txt").read_text() == "quota and polling example"
    print("PASS exhausted watch budget, polling, disk pause and recovery")


def edits_during_scan(base, args):
    repo = base/"concurrent"
    repo.mkdir()
    for index in range(8000):
        (repo/f"source-{index:05}.dat").touch()
    body = repo/"ready.txt"
    body.write_text("initial indexing fixture body")
    prepared = base/"prepared-subtree"
    prepared.mkdir()
    (prepared/"nested.txt").write_text("new subtree during scan")
    with Atlas(base/"concurrent-service", args.bin_dir, args.pipes) as atlas:
        root = atlas.add(repo)
        eventually(lambda: atlas.json("roots", "list")["roots"][0]["job"] == "leased")
        for version in range(32):
            body.write_text(f"concurrent scan revision {version}")
        prepared.rename(repo/"new-directory")
        atlas.wait(root)
        assert len(result(atlas, "--literal", "concurrent scan revision 31")) == 1
        assert len(result(atlas, "--literal", "new subtree during scan")) == 1
        assert not result(atlas, "--literal", "initial indexing fixture body")
    print("PASS concurrent edits and moved-in coverage during the initial crawl")


def watch_overflow(base, args):
    repo = base/"burst"
    repo.mkdir()
    capacity = int(Path("/proc/sys/fs/inotify/max_queued_events").read_text())
    if capacity > 65536:
        return print("SKIP queue overflow fixture with unusually high kernel limit")
    with Atlas(base/"burst-service", args.bin_dir, args.pipes) as atlas:
        root = atlas.add(repo)
        atlas.wait(root)
        atlas.process.send_signal(signal.SIGSTOP)
        try:
            for index in range(capacity+100):
                path = repo/f"burst-{index}"
                path.touch()
                path.unlink()
            (repo/"visible.txt").write_text("recover missed filesystem notification")
        finally:
            atlas.process.send_signal(signal.SIGCONT)
        eventually(lambda: atlas.json("status")["watch_overflows"] >= 1, timeout=40)
        assert eventually(lambda: result(atlas, "--literal", "recover missed filesystem notification"))
        assert atlas.wait(root)["files"] == 1
    print("PASS real inotify queue overflow and reconciliation")



def compaction(base, args):
    if not (args.faults or args.pipes):
        return
    repo = base/"compaction-source"
    repo.mkdir()
    for directory in range(48):
        group = repo/f"group-{directory:03}"
        group.mkdir()
        for index in range(1000):
            (group/f"file-{index:04}.dat").touch()
    (repo/"known.txt").write_text("merge recovery exact marker")
    atlas = Atlas(base/"compaction", args.bin_dir, args.pipes)
    try:
        atlas.start(DEVATLAS_TEST_CRASH="projection_compaction")
        root = atlas.add(repo)
        assert atlas.process.wait(timeout=90) == -9
        atlas.stop()
        atlas.start()
        status = atlas.wait(root, timeout=90)
        assert status["files"] == 48001
        assert len(result(atlas, "--literal", "merge recovery exact marker")) == 1
    finally:
        atlas.stop()
    print("PASS forced termination during Tantivy segment compaction and replay")


def native_ipc(base, args):
    if args.pipes:
        return
    with Atlas(base/"native-ipc", args.bin_dir, False) as atlas:
        def connected():
            client = socket.socket(socket.AF_UNIX)
            client.settimeout(5)
            client.connect(str(atlas.socket))
            return client

        with connected() as oversized:
            oversized.sendall(struct.pack("!I", 1024*1024+1))
            assert not oversized.recv(1)
        with connected() as slow:
            started = time.monotonic()
            slow.sendall(b"\x00")
            assert not slow.recv(1)
            assert 1.0 < time.monotonic()-started < 4.0
        clients = [connected() for _ in range(12)]
        try:
            for client in clients:
                client.sendall(b"\x00")
            time.sleep(.1)
            with connected() as excess:
                assert not excess.recv(1)
        finally:
            for client in clients:
                client.close()
        atlas.run("doctor")
    print("PASS native protocol frame cap, absolute deadline and 12-peer limit")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", default="target/release")
    parser.add_argument("--pipes", action="store_true")
    parser.add_argument("--faults", action="store_true", help="exercise the test-feature kill checkpoints")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="atlas-m1-") as tmp:
        base = Path(tmp)
        if os.geteuid() == 0:
            raise RuntimeError("Run this suite as an ordinary user")
        smoke(base, args)
        recovery(base, args)
        quota_and_poll(base, args)
        edits_during_scan(base, args)
        watch_overflow(base, args)
        native_ipc(base, args)
        compaction(base, args)


if __name__ == "__main__":
    main()
