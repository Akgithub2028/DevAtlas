"""Offline inference and retrieval acceptance using the pinned model artifacts."""
import argparse
from collections import defaultdict
import json
import math
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time

from PIL import Image, ImageDraw
from atlas_harness import Atlas, eventually
from milestone2 import text_pdf


def make_corpus(root):
    root.mkdir()
    (root / "precision.txt").write_text(
        "Half precision graphics inference failed when converting a tensor. "
        "The GPU returned an invalid data type for this matrix multiplication. "
        "The workaround reruns the numerical benchmark using full precision."
    )
    (root / "deployment.txt").write_text(
        "Deployment documentation covers reverse proxies, SSH access and Nginx updates."
    )
    text_pdf(root / "report.pdf")
    (root / "analysis.ipynb").write_text(json.dumps({"nbformat": 4, "cells": [{
        "cell_type": "markdown", "id": "notes-1",
        "source": "Eager warmup route reproduced a dtype regression in the analysis notebook."
    }]}))
    (root / "kernels.py").write_text(
        "# Accelerated model execution fell back after invalid tensors.\n"
        "def decode_precision():\n    return 'full precision benchmark'\n"
    )
    (root / "archive.py").write_text(
        "# Disk archive retention and cleanup.\n"
        "def decode_precision():\n    return 'zip archives'\n"
    )
    icon = Image.new("RGB", (320, 240), "white")
    ImageDraw.Draw(icon).ellipse((90, 50, 230, 190), fill="red")
    icon.save(root / "circle.png")
    icon = Image.new("RGB", (320, 240), "white")
    ImageDraw.Draw(icon).polygon([(160, 30), (260, 200), (60, 200)], fill="green")
    icon.save(root / "triangle.png")
    subprocess.run([
        "/usr/bin/ffmpeg", "-v", "error", "-loop", "1", "-i", str(root / "triangle.png"),
        "-an", "-t", "1", "-threads", "1", "-pix_fmt", "yuv420p", str(root / "geometry.mp4"),
    ], check=True)


def metrics(ranking, relevant):
    positions = [num for num, key in enumerate(ranking[:10], 1) if key in relevant]
    dcg = sum(1 / math.log2(pos + 1) for pos in positions)
    ideal = sum(1 / math.log2(pos + 1) for pos in range(1, min(10, len(relevant)) + 1))
    return len(positions) / len(relevant), 1 / positions[0] if positions else 0, dcg / ideal


def call(atlas, *args, check=True):
    return subprocess.run([atlas.bin_dir / "devatlas", *args], env=atlas.env, capture_output=True,
                          text=True, check=check, timeout=60)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", default="target/debug")
    parser.add_argument("--packs", type=Path, required=True)
    parser.add_argument("--runtime", type=Path, required=True)
    parser.add_argument("--whisper", type=Path)
    parser.add_argument("--pipes", action="store_true")
    parser.add_argument("--rounds", type=int, default=5)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="atlas-m2-cpu-") as temp:
        base = Path(temp)
        root = base / "root"
        make_corpus(root)
        other = base / "other"
        other.mkdir()
        (other / "denied.txt").write_text((root / "precision.txt").read_text())
        runtime = {"DEVATLAS_ONNX_RUNTIME": str(args.runtime.resolve())}
        if args.whisper:
            runtime["DEVATLAS_WHISPER_CLI"] = str(args.whisper.resolve())
            subprocess.run(["espeak-ng", "-w", str(root / "speech.wav"),
                            "The graphics kernel failed during inference."], check=True)
        atlas = Atlas(base / "service", args.bin_dir, args.pipes, **runtime)
        for pack in ("minilm", "clip", "whisper" if args.whisper else "ocr"):
            status = json.loads(call(atlas, "models", "import", pack, str(args.packs / pack)).stdout)
            assert next(value for value in status["packs"] if value["name"] == pack)["state"] == "available"
        for pack, size in (("minilm", 384), ("clip", 512)):
            probe = json.loads(call(atlas, "models", "probe", pack, "a screenshot of a kernel panic").stdout)
            assert len(probe["vector"]) == size and math.isclose(
                sum(n * n for n in probe["vector"]), 1, abs_tol=1e-4
            )
            expected = .014121 if pack == "minilm" else .0007495
            assert math.isclose(probe["vector"][0], expected, abs_tol=2e-3)
            assert json.loads(call(atlas, "models", "probe", pack, "tensor " * 300).stdout)["truncated"]
            blank = json.loads(call(atlas, "models", "probe", pack, "").stdout)
            assert len(blank["vector"]) == size
        with atlas:
            started_index = time.monotonic()
            atlas.json("enrichment", "pause")
            atlas.json("enrichment", "battery-on")
            root_id = atlas.add(root)
            other_id = atlas.add(other, workspace="other")
            eventually(lambda: atlas.json("status")["enrichment_pause"] == "user")
            assert atlas.json("status")["vector_count"] == 0
            atlas.json("enrichment", "resume")
            atlas.wait(root_id)
            atlas.wait(other_id)
            catalog = atlas.directory / "data" / "devatlas" / "catalog.sqlite"

            expected_vectors = len(list(root.iterdir())) + len(list(other.iterdir()))

            def vectorized():
                with sqlite3.connect(catalog) as db:
                    return db.execute("select count(distinct file) from vector_jobs where state='indexed'").fetchone()[0] >= expected_vectors

            eventually(vectorized, timeout=80, interval=.25)
            print(f"{expected_vectors} files vectorized in {time.monotonic()-started_index:.2f}s")
            semantic = atlas.json("search", "--root", root_id, "--semantic",
                                  "kind:text graphics accelerator error in reduced numerical precision")["hits"]
            assert semantic[0]["path"].endswith("precision.txt"), semantic
            assert all(hit["root"] == root_id for hit in semantic)
            assert atlas.json("resolve", semantic[0]["id"])["hits"][0]["evidence"] == "text_similarity"
            exact = atlas.json("search", "--root", root_id, "--hybrid", "precision.txt")["hits"]
            assert exact[0]["path"].endswith("precision.txt"), exact
            visual = atlas.json("search", "--root", root_id, "--semantic",
                                "kind:image a red circle on a white background")["hits"]
            assert visual[0]["path"].endswith("circle.png") and visual[0]["evidence"] == "visual_similarity", visual
            example = atlas.json("search", "--root", root_id, "--image-example", str(root / "triangle.png"),
                                 "kind:video")["hits"]
            assert example[0]["path"].endswith("geometry.mp4") and example[0]["location"]["kind"] == "media", example
            assert atlas.run("search", "--root", other_id, "--image-example", root / "triangle.png", check=False).returncode
            if args.whisper:
                speech = eventually(lambda: atlas.json("search", "--literal", "during inference")["hits"], timeout=20)
                assert any(hit["path"].endswith("speech.wav") and 0 < hit["location"]["end_ms"] <= 3500 for hit in speech), speech

            measured = defaultdict(list)
            cases = [
                ("filename", "precision.txt", {"precision.txt"}),
                ("text", "kind:text accelerator fault converting half precision matrices", {"precision.txt"}),
                ("image", "kind:image a red circle on a white background", {"circle.png"}),
                ("video", "kind:video a green triangle on a white background", {"geometry.mp4"}),
                ("PDF", "kind:pdf change in tensor data types", {"report.pdf"}),
                ("notebook", "kind:notebook startup procedure reproduced a regression", {"analysis.ipynb"}),
                ("code", "kind:code accelerator execution failed with invalid tensor", {"kernels.py"}),
            ]
            if args.whisper:
                cases.append(("audio", "kind:audio graphics accelerator failure during inference", {"speech.wav"}))
            for name, flag, query in (
                ("literal", "--literal", "GPU returned an invalid data type"),
                ("regex", "--regex", r"invalid data type for this matrix"),
            ):
                started = time.monotonic()
                hits = atlas.json("search", "--root", root_id, flag, query)["hits"]
                recall, mrr, ndcg = metrics([Path(hit["path"]).name for hit in hits], {"precision.txt"})
                assert recall == 1
                print(f"exact    {name:8} recall@10={recall:.2f} MRR={mrr:.2f} NDCG@10={ndcg:.2f} "
                      f"{(time.monotonic()-started)*1000:.0f}ms")
            for round_number in range(args.rounds):
                for modality, query, expected in cases:
                    for name, flag in (("lexical", []), ("semantic", ["--semantic"]), ("hybrid", ["--hybrid"])):
                        started = time.monotonic()
                        hits = atlas.json("search", "--root", root_id, *flag, query)["hits"]
                        elapsed = (time.monotonic() - started) * 1000
                        rank = [Path(hit["path"]).name for hit in hits]
                        scores = metrics(rank, expected)
                        measured[name].append((*scores, elapsed))
                        if round_number == 0:
                            print(f"{modality:8} {name:8} recall@10={scores[0]:.2f} MRR={scores[1]:.2f} "
                                  f"NDCG@10={scores[2]:.2f} {elapsed:.0f}ms")
            for name, rows in measured.items():
                recall, mrr, ndcg = (sum(col) / len(col) for col in list(zip(*rows))[:3])
                times = sorted(row[3] for row in rows)
                quantiles = [times[math.ceil(len(times)*p)-1] for p in (.50, .95, .99)]
                print(f"{name:8} n={len(times)} recall@10={recall:.2f} MRR={mrr:.2f} NDCG@10={ndcg:.2f} "
                      f"p50/p95/p99={quantiles[0]:.0f}/{quantiles[1]:.0f}/{quantiles[2]:.0f}ms")

            status = atlas.json("status")
            pack = next(p for p in status["models"]["packs"] if p["name"] == "minilm")
            weight = atlas.directory / "data" / "devatlas" / "models" / "minilm" / pack["revision"] / "onnx/model_quantized.onnx"
            with weight.open("rb+") as model:
                model.write(b"INVALID")
            assert atlas.run("resolve", semantic[0]["id"], check=False).returncode
            lexical = atlas.json("search", "--literal", "Half precision")["hits"]
            assert any(hit["root"] == root_id for hit in lexical)
            repaired = json.loads(call(atlas, "models", "import", "minilm", str(args.packs / "minilm")).stdout)
            assert next(p for p in repaired["packs"] if p["name"] == "minilm")["state"] == "available"
            assert atlas.json("resolve", semantic[0]["id"])["hits"][0]["evidence"] == "text_similarity"
            if args.whisper:
                # The pack ledger counts each allocated artifact path. Hardlinks
                # exercise that limit without reserving hundreds of MB in /tmp.
                store = atlas.directory / "data/devatlas/models"
                for offset in range(36):
                    os.link(weight, store / f"budget-fixture-{offset}")
                blocked = call(atlas, "models", "import", "ocr", str(args.packs / "ocr"), check=False)
                assert blocked.returncode and "disk budget" in blocked.stderr
                print("Verified offline model repair and pack-pool cap")
    print("Verified CPU vectors, scoped hybrid and image retrieval, runtime pause, and pack invalidation.")


if __name__ == "__main__":
    main()
