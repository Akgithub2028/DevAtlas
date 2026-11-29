#!/usr/bin/env python3
import argparse
import json
import os
import platform
import random
import resource
import statistics
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
from atlas_harness import Atlas, eventually, string, uint


def generate(directory, count, fanout):
    for first in range(0, count, fanout):
        folder = directory / f"shard-{first//fanout:06}"
        folder.mkdir()
        for index in range(first, min(first+fanout, count)):
            (folder/f"artifact-{index:07}.dat").touch()
        (folder/"benchmark.py").write_text(
            f"def benchmark_fp16():\n    raise RuntimeError('CPU fixture CUDA out of memory {first}')\n"
        )


class BudgetSampler:
    def __init__(self, directory):
        self.directory = directory
        self.stopped = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.peak = 0
        self.free_floor = None

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_):
        self.stopped.set()
        self.thread.join()

    def run(self):
        while not self.stopped.is_set():
            allocated = 0
            for folder in ("data", "cache"):
                for entry in (self.directory/folder).rglob("*"):
                    try:
                        allocated += entry.lstat().st_blocks * 512
                    except FileNotFoundError:
                        continue
            self.peak = max(self.peak, allocated)
            stats = os.statvfs(self.directory)
            available = stats.f_bavail * stats.f_frsize
            self.free_floor = available if self.free_floor is None else min(self.free_floor, available)
            self.stopped.wait(.1)


def percentiles(samples):
    ordered = sorted(samples)
    return {
        "p50": round(statistics.median(samples), 3),
        "p95": round(ordered[(len(ordered)*95+99)//100-1], 3),
        "p99": round(ordered[(len(ordered)*99+99)//100-1], 3),
        "samples": len(samples),
    }


def rss(pid):
    status = Path(f"/proc/{pid}/status").read_text()
    value = lambda key: int(next(line.split()[1] for line in status.splitlines() if line.startswith(key)))
    return {"current_kib": value("VmRSS:"), "peak_kib": value("VmHWM:")}


def query(atlas, text, literal=False):
    fields = atlas.raw(6, string(5, "scale") + string(6, text) + uint(10, 20) + uint(12, int(literal)))
    assert not any(key == 4 for key, _ in fields), fields
    return sum(key == 6 for key,_ in fields)


def time_queries(atlas, sample):
    rows = []
    for text, literal in sample:
        started = time.perf_counter_ns()
        hits = query(atlas, text, literal)
        elapsed_ms = (time.perf_counter_ns()-started)/1_000_000
        assert hits > 0, text
        rows.append(elapsed_ms)
    return percentiles(rows)


def changes(atlas, corpus):
    timings = []
    for index in range(8):
        path = corpus/f"update-{index}.txt"
        replacement = corpus/f"renamed-{index}.txt"
        outputs = [
            (lambda: path.write_text("update mark one"), "update mark one", True),
            (lambda: path.write_text("update mark two"), "update mark two", True),
            (lambda: path.rename(replacement), f"name:{replacement.name}", True),
            (replacement.unlink, f"name:{replacement.name}", False),
        ]
        for operation, needle, present in outputs:
            started = time.perf_counter_ns()
            operation()
            lexical = needle.startswith("name:")
            eventually(lambda: bool(query(atlas,needle,not lexical)) == present, interval=.008)
            timings.append((time.perf_counter_ns()-started)/1_000_000)
    return percentiles(timings)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", default="target/release")
    parser.add_argument("--pipes", action="store_true")
    parser.add_argument("--files", type=int, default=10000)
    parser.add_argument("--fanout", type=int, default=1000)
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--queries", type=int, default=1000)
    args = parser.parse_args()
    if not 1 <= args.files <= 1_020_000 or not 1 <= args.fanout <= 4096 or not 10 <= args.queries <= 5000:
        parser.error("file, fanout or query count outside supported benchmark range")
    with tempfile.TemporaryDirectory(prefix="atlas-bench-") as tmp:
        root = Path(tmp)
        stats = os.statvfs(root)
        if stats.f_favail < args.files+10_000 or stats.f_bavail*stats.f_frsize < 4_000_000_000:
            parser.error("benchmark requires 4 GB free and enough inodes for the generated tree")
        corpus = root/"corpus"
        corpus.mkdir()
        started = time.monotonic()
        generate(corpus, args.files, args.fanout)
        generation_seconds = time.monotonic()-started
        with Atlas(root/"service", args.bin_dir, args.pipes) as atlas, BudgetSampler(atlas.directory) as budget:
            started = time.monotonic()
            root_id = atlas.add(corpus,workspace="scale")
            status = atlas.wait(root_id, timeout=900)
            scan_seconds = time.monotonic()-started
            assert status["files"] == args.files+(args.files+args.fanout-1)//args.fanout, status
            randomizer = random.Random(args.seed)
            by_name = [(f"name:artifact-{randomizer.randrange(args.files):07}.dat",False)
                       for _ in range(args.queries+50)]
            by_text = [("CUDA out of memory",True)] * (args.queries+50)
            for text, literal in by_name[:50]+by_text[:50]:
                assert query(atlas,text,literal)
            memory = rss(atlas.process.pid)
            name_ms = time_queries(atlas, by_name[50:])
            text_ms = time_queries(atlas, by_text[50:])
            lag_ms = changes(atlas,corpus)
            proc_io = dict(line.split(": ",1) for line in Path(f"/proc/{atlas.process.pid}/io").read_text().splitlines())
            proc_cpu = Path(f"/proc/{atlas.process.pid}/stat").read_text().split(") ",1)[1].split()
            hz = os.sysconf("SC_CLK_TCK")
            report = {
                "platform": platform.platform(), "transport": "inherited protobuf pipes" if args.pipes else "Unix socket",
                "seed": args.seed, "fanout": args.fanout, "files": status["files"],
                "content_files": status["content_files"], "fixture_generation_seconds": round(generation_seconds,3),
                "reconciliation_seconds": round(scan_seconds,3), "catalog_projection_bytes": status["bytes"],
                "sampled_peak_index_bytes": budget.peak,
                "sampled_free_space_floor_bytes": budget.free_floor,
                "daemon_idle_rss_kib": memory["current_kib"], "daemon_peak_rss_kib": rss(atlas.process.pid)["peak_kib"],
                "daemon_read_bytes": int(proc_io["read_bytes"]), "daemon_write_bytes": int(proc_io["write_bytes"]),
                "daemon_cpu_seconds": (int(proc_cpu[11])+int(proc_cpu[12]))/hz,
                "exact_filename_ms": name_ms, "exact_literal_ms": text_ms, "event_visibility_ms": lag_ms,
            }
            print(json.dumps(report,indent=2), flush=True)


if __name__ == "__main__":
    main()
