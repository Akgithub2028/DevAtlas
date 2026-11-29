"""Milestone 2 normal-entry-point fixture and assertions."""
import argparse
import json
import os
import subprocess
from pathlib import Path
import tempfile

from atlas_harness import Atlas, eventually


def text_pdf(path):
    """Two-page PDF with a unique second-page search term."""
    stream = b"BT /F1 20 Tf 36 140 Td (Tensor conversion mismatch) Tj ET"
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] "
        b"/Resources << /Font << /F1 5 0 R >> >> /Contents 6 0 R >>",
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        b"<< /Length %d >>\nstream\n" % len(stream) + stream + b"\nendstream",
    ]
    data = bytearray(b"%PDF-1.4\n")
    offsets = [0]
    for index, content in enumerate(objects, 1):
        offsets.append(len(data))
        data.extend(b"%d 0 obj\n" % index + content + b"\nendobj\n")
    xref = len(data)
    data.extend(b"xref\n0 %d\n0000000000 65535 f \n" % len(offsets))
    for offset in offsets[1:]:
        data.extend(b"%010d 00000 n \n" % offset)
    data.extend(b"trailer\n<< /Size %d /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n" % (len(offsets), xref))
    path.write_bytes(data)


def captioned_video(root):
    captions = root.parent / "captions.srt"
    captions.write_text("1\n00:00:01,250 --> 00:00:02,750\nDevice precision fallback\n")
    subprocess.run([
        "/usr/bin/ffmpeg", "-hide_banner", "-loglevel", "error", "-nostdin",
        "-f", "lavfi", "-i", "color=c=navy:s=128x96:r=12:d=3",
        "-i", str(captions), "-threads", "1", "-c:v", "mpeg4", "-c:s", "srt",
        str(root / "screen.mkv"),
    ], check=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", default="target/debug")
    parser.add_argument("--pipes", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="atlas-m2-") as temp:
        base = Path(temp)
        root = base / "root"
        root.mkdir()
        text_pdf(root / "report.pdf")
        captioned_video(root)
        (root / "context.py").write_text("CONTEXT = 1\n")
        (root / "kernels.py").write_text("import context\ndef recover_precision(tensor):\n    return tensor\n")
        (root / "debug.ipynb").write_text(json.dumps({"nbformat": 4, "cells": [
            {"cell_type": "markdown", "id": "incident-title", "source": ["Observed quartz variance"]},
            {"cell_type": "code", "source": "calibrated_tensor = 12", "outputs": [
                {"output_type": "stream", "text": "sensitive output token"},
                {"output_type": "display_data", "data": {"text/html": "dangerous markup", "image/png": "AAA"}},
            ]},
        ]}))
        (root / "broken.pdf").write_bytes(b"invalid")
        subprocess.run(["git", "init", "--quiet", str(root)], check=True)
        subprocess.run(["git", "-C", str(root), "add", "kernels.py"], check=True)
        subprocess.run(["git", "-C", str(root), "-c", "user.name=Fixture",
                        "-c", "user.email=fixture@localhost", "commit", "--quiet",
                        "-m", "Reconcile half precision kernel"], check=True)
        atlas = Atlas(base / "service", args.bin_dir, args.pipes)
        with atlas:
            root_id = atlas.add(root)
            atlas.wait(root_id)
            eventually(lambda: atlas.json("status")["enrichment_pending"] == 0)
            hits = eventually(lambda: atlas.json("search", "--literal", "--", "Tensor conversion")["hits"])
            hit, = hits
            assert hit["location"]["kind"] == "pdf_page", hit
            assert hit["location"]["page"] == 2, hit
            assert atlas.json("resolve", hit["id"])["hits"][0]["location"] == hit["location"]
            assert atlas.json("preview", hit["id"])["preview_png"].startswith("89504e470d0a1a0a")
            inspected = atlas.json("inspect", root / "kernels.py")["hits"][0]
            assert "recover_precision" in inspected["snippet"]
            assert atlas.run("inspect", base, check=False).returncode
            broken = eventually(lambda: atlas.json("search", "name:broken.pdf")["hits"])
            assert broken[0]["state"] == "decode_failed", broken
            assert atlas.json("status")["enrichment_partial"] >= 1
            caption = eventually(lambda: atlas.json("search", "precision fallback")["hits"])[0]
            assert caption["location"]["kind"] == "media", caption
            assert caption["location"]["start_ms"] == 1250 and caption["location"]["end_ms"] == 2750, caption
            symbol = atlas.json("search", "symbol:recover_precision")["hits"][0]
            assert symbol["location"]["kind"] == "symbol" and symbol["line"] == 2, symbol
            assert atlas.json("resolve", symbol["id"])["hits"][0]["location"]["column"] == 5
            dependency = atlas.json("search", "import:context")["hits"][0]
            assert dependency["location"]["dependency_state"] == "resolved", dependency
            (root / "context.py").unlink()
            assert atlas.json("resolve", dependency["id"])["hits"][0]["location"]["dependency_state"] == "unresolved"
            cell = atlas.json("search", "quartz variance")["hits"][0]
            assert cell["location"]["cell"] == "incident-title", cell
            legacy = atlas.json("search", "--literal", "calibrated_tensor")["hits"][0]
            assert legacy["location"]["cell"].startswith("legacy:1:"), legacy
            assert not atlas.json("search", "sensitive output token")["hits"]
            assert not atlas.json("search", "dangerous markup")["hits"]
            commit = eventually(lambda: atlas.json("search", "kind:git half precision")["hits"])[0]
            assert "kernels.py" in commit["snippet"], commit
            assert len(commit["location"]["oid"]) == 40
            assert atlas.json("hit", commit["id"])["hits"][0]["location"] == commit["location"]
            assert atlas.run("hit", "--root", "unrelated", commit["id"], check=False).returncode
            os.unlink(root / "report.pdf")
            assert atlas.run("resolve", hit["id"], check=False).returncode
            atlas.json("roots", "remove", root_id)
            assert not atlas.json("search", "Tensor conversion")["hits"]
            assert atlas.run("hit", commit["id"], check=False).returncode
    print("M2 PDF and captions, typed page and time locators, decoder failure and stale hit verified")


if __name__ == "__main__":
    main()
