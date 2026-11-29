#!/usr/bin/env python3
"""Run the fault-enabled daemon on a disposable FUSE volume and observe real ENOSPC."""

import argparse
import errno
import os
import subprocess
import tempfile
from pathlib import Path

from atlas_harness import Atlas, eventually


def test_volume(fuse2fs, bin_dir):
    with tempfile.TemporaryDirectory(prefix="atlas-volume-") as work:
        root = Path(work)
        volume = root/"volume"
        volume.mkdir()
        image = root/"volume.img"
        with image.open("wb") as file:
            file.truncate(16*1024*1024)
        subprocess.run(["mke2fs", "-q", "-t", "ext2", "-F", "-m", "0", "-E",
                        f"root_owner={os.getuid()}:{os.getgid()}", image], check=True)
        process = subprocess.Popen([fuse2fs, "-f", image, volume],
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE)

        def mounted():
            if process.poll() is not None:
                raise RuntimeError(process.stderr.read().decode())
            return os.path.ismount(volume)

        try:
            eventually(mounted)
            source = root/"source"
            source.mkdir()
            known = source/"known.txt"
            known.write_text("preexisting indexed body", encoding="utf-8")
            with Atlas(root/"service", bin_dir, False, XDG_DATA_HOME=str(volume),
                       DEVATLAS_TEST_DISPOSABLE_VOLUME="1") as atlas:
                scope = atlas.add(source)
                baseline = atlas.wait(scope)
                assert baseline["files"] == 1
                filler = volume/"pressure"
                exhausted = False
                with filler.open("wb", buffering=0) as allocate:
                    for _ in range(130):
                        try:
                            allocate.write(bytes(128*1024))
                        except OSError as error:
                            if error.errno != errno.ENOSPC:
                                raise
                            exhausted = True
                            break
                assert exhausted, "the disposable volume did not return ENOSPC"
                for index in range(40):
                    (source/f"pending-{index:02}.txt").write_text(
                        "index resumed after full volume\n" + f"{index:03}\n"*28000,
                        encoding="utf-8")
                eventually(lambda: atlas.json("status")["write_paused"], timeout=30)
                assert atlas.json("search", "--literal", "preexisting indexed body")["hits"]
                filler.unlink()
                eventually(lambda: atlas.json("search","--literal","index resumed after full volume")["hits"],
                           timeout=45)
                assert atlas.wait(scope,timeout=45)["files"] == 41
                assert not atlas.json("status")["write_paused"]
                assert known.read_text() == "preexisting indexed body"
        finally:
            if os.path.ismount(volume):
                subprocess.run(["fusermount3", "-u", volume], check=True)
            if process.poll() is None:
                process.terminate()
            process.communicate(timeout=5)
    print("PASS genuine ENOSPC on a 16 MiB disposable volume, degraded coverage and automatic recovery")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--fuse2fs", type=Path, required=True)
    parser.add_argument("--bin-dir", type=Path, required=True)
    args = parser.parse_args()
    test_volume(args.fuse2fs, args.bin_dir)
