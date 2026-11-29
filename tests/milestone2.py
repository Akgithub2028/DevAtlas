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


def late_caption(root):
    captions = root.parent / "late.srt"
    captions.write_text("1\n00:01:05,250 --> 00:01:06,750\nLate window calibration\n")
    subprocess.run([
        "/usr/bin/ffmpeg", "-hide_banner", "-loglevel", "error", "-nostdin",
        "-f", "lavfi", "-i", "color=c=navy:s=64x48:r=1:d=70",
        "-i", str(captions), "-threads", "1", "-c:v", "mpeg4", "-g", "1",
        "-c:s", "srt", str(root / "late.mkv"),
    ], check=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", default="target/debug")
    parser.add_argument("--pipes", action="store_true")
    parser.add_argument("--ocr-pack", type=Path)
    parser.add_argument("--ocr-runtime", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="atlas-m2-") as temp:
        base = Path(temp)
        root = base / "root"
        root.mkdir()
        text_pdf(root / "report.pdf")
        (root / "benchmark.toml").write_text('precision = "fp16"\n')
        (root / "pipeline.yaml").write_text('decoder: cpu\n')
        (root / "limits.json").write_text('{"batch_size": 32}\n')
        (root / "runtime.ini").write_text('[input]\nwindow_ms=2500\n')
        captioned_video(root)
        late_caption(root)
        for name in ("short.wav", "short.mp3", "short.flac", "silent.mp4", "silent.webm"):
            if name.startswith("short"):
                media = ["-f", "lavfi", "-i", "anullsrc=r=16000:cl=mono"]
            else:
                media = ["-f", "lavfi", "-i", "color=c=white:s=128x96:r=12"]
            subprocess.run(["/usr/bin/ffmpeg", "-v", "error", "-threads", "1", *media,
                            "-t", "1", "-threads", "1", str(root / name)], check=True)
        (root / "context.py").write_text("CONTEXT = 1\n")
        (root / "extension.go").write_text('package local\nimport "example.net/tool/dep"\n')
        (root / "alias.py").write_text("service_alias = enabled\n")
        (root / "kernels.py").write_text("import context\ndef recover_precision(tensor):\n    return tensor\n")
        (root / "debug.ipynb").write_text(json.dumps({"nbformat": 4, "cells": [
            {"cell_type": "markdown", "id": "incident-title", "source": ["Observed quartz variance"]},
            {"cell_type": "code", "source": "calibrated_tensor = 12", "outputs": [
                {"output_type": "stream", "text": "sensitive output token"},
                {"output_type": "display_data", "data": {"text/html": "dangerous markup", "image/png": "AAA"}},
            ]},
        ]}))
        (root / "broken.pdf").write_bytes(b"invalid")
        (root / "broken.mp4").write_bytes(b"invalid")
        subprocess.run(["git", "init", "--quiet", str(root)], check=True)
        subprocess.run(["git", "-C", str(root), "add", "kernels.py"], check=True)
        subprocess.run(["git", "-C", str(root), "-c", "user.name=Fixture",
                        "-c", "user.email=fixture@localhost", "commit", "--quiet",
                        "-m", "Reconcile half precision kernel"], check=True)
        if args.ocr_pack:
            from PIL import Image, ImageDraw, ImageFont
            for text, filename in [("CUDASCREEN TOKEN", "screen.png"), ("SCANNED KERNEL", "scan.pdf")]:
                image = Image.new("RGB", (760, 240), "white")
                font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", 62)
                ImageDraw.Draw(image).text((40, 65), text, fill="black", font=font)
                image.save(root / filename)
                if filename == "screen.png":
                    image.save(root / "screen.jpg")
                    image.save(root / "screen.webp")
        options = {"DEVATLAS_TESSERACT_RUNTIME": str(args.ocr_runtime.resolve())} if args.ocr_runtime else {}
        linked = base / "linked"
        subprocess.run(["git", "-C", str(root), "worktree", "add", "--quiet", "--detach", str(linked)], check=True)
        atlas = Atlas(base / "service", args.bin_dir, args.pipes, **options)
        if args.ocr_pack:
            subprocess.run([atlas.bin_dir / "devatlas", "models", "import", "ocr", args.ocr_pack],
                           env=atlas.env, check=True, stdout=subprocess.DEVNULL)
        with atlas:
            atlas.json("enrichment", "battery-on")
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
            assert atlas.json("search", "name:broken.mp4")["hits"][0]["state"] == "decode_failed"
            assert atlas.json("status")["enrichment_partial"] >= 1
            for name in ("short.wav", "short.mp3", "short.flac", "silent.mp4", "silent.webm"):
                media = atlas.json("search", f"name:{name}")["hits"][0]
                assert media["kind"] in ("audio", "video") and media["state"] in ("indexed", "partial"), media
            if args.ocr_pack:
                matches = eventually(lambda: hits if len(hits := atlas.json("search", "CUDASCREEN TOKEN")["hits"]) == 3 else None)
                for ocr in matches:
                    assert ocr["location"]["kind"] == "image" and ocr["location"]["bbox"][2] > 0, ocr
                scan = eventually(lambda: atlas.json("search", "SCANNED KERNEL")["hits"])[0]
                assert scan["location"]["page"] == 1 and scan["location"]["bbox"][2] > 0, scan
                print("Verified rendered OCR screenshot and scanned PDF with bounding boxes")
            caption = eventually(lambda: atlas.json("search", "precision fallback")["hits"])[0]
            assert caption["location"]["kind"] == "media", caption
            assert caption["location"]["start_ms"] == 1250 and caption["location"]["end_ms"] == 2750, caption
            assert not atlas.json("search", "--literal", "Late window calibration")["hits"]
            media_id = atlas.json("search", "name:late.mkv")["hits"][0]["id"]
            atlas.json("analyze-media", media_id, "--start-ms", "63000", "--end-ms", "69000")
            late = eventually(lambda: atlas.json("search", "--literal", "Late window calibration")["hits"])[0]
            assert late["location"]["start_ms"] == 65250 and late["location"]["end_ms"] == 66750, late
            analyzed = atlas.json("hit", late["id"])["hits"][0]["media_coverage"]
            assert {"start_ms": 63000, "end_ms": 69000, "speech": "captions"} in analyzed
            assert atlas.run("analyze-media", media_id, "--start-ms", "100", "--end-ms", "90000",
                             check=False).returncode
            symbol = atlas.json("search", "symbol:recover_precision")["hits"][0]
            assert symbol["location"]["kind"] == "symbol" and symbol["line"] == 2, symbol
            assert atlas.json("resolve", symbol["id"])["hits"][0]["location"]["column"] == 5
            dependency = atlas.json("search", "import:context")["hits"][0]
            assert dependency["location"]["dependency_state"] == "resolved", dependency
            (root / "context.py").unlink()
            assert atlas.json("resolve", dependency["id"])["hits"][0]["location"]["dependency_state"] == "unresolved"
            for key in ["precision", "decoder", "batch_size", "window_ms"]:
                config = atlas.json("search", f"key:{key}")["hits"][0]
                assert config["location"]["kind"] == "config_key", config
                assert config["location"]["symbol"] == key
            go_root = base / "go-project"
            (go_root / "dep").mkdir(parents=True)
            (go_root / "go.mod").write_text("module example.net/tool\n")
            (go_root / "dep/api.go").write_text("package dep\n")
            go_id = atlas.add(go_root)
            atlas.wait(go_id)
            cross = atlas.json("search", "--workspace", "incident", "import:example.net/tool/dep")["hits"][0]
            assert cross["location"]["dependency_path"] == str(go_root / "dep"), cross
            local = atlas.json("search", "--root", root_id, "import:example.net/tool/dep")["hits"][0]
            assert local["location"]["dependency_state"] == "unresolved"
            lsp = base / "lsp.json"
            start = {"line": 0, "character": 0}
            lsp.write_text(json.dumps([{
                "name": "service_alias",
                "range": {"start": start, "end": {"line": 0, "character": 23}},
                "selectionRange": {"start": start, "end": {"line": 0, "character": 13}},
            }]))
            atlas.json("lsp-import", root / "alias.py", lsp)
            exported = eventually(lambda: atlas.json("search", "symbol:service_alias")["hits"])
            assert exported[0]["location"]["line"] == 1
            assert atlas.run("lsp-import", lsp, lsp, check=False).returncode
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
            linked_id = atlas.add(linked, workspace="linked")
            atlas.wait(linked_id)
            assert not atlas.json("search", "--root", linked_id, "kind:git half precision")["hits"]
            atlas.json("roots", "git-metadata", linked_id, root / ".git")
            history = eventually(lambda: atlas.json("search", "--root", linked_id, "kind:git half precision")["hits"])
            assert history[0]["location"]["oid"] == commit["location"]["oid"]
            atlas.json("roots", "git-metadata", linked_id, "off")
            assert atlas.run("resolve", history[0]["id"], check=False).returncode
            (root / "change.txt").write_text("branch movement\n")
            subprocess.run(["git", "-C", str(root), "add", "change.txt"], check=True)
            subprocess.run(["git", "-C", str(root), "-c", "user.name=Fixture",
                            "-c", "user.email=fixture@localhost", "commit", "--quiet",
                            "-m", "Repeat baseline calibration"], check=True)
            atlas.json("roots", "git-history", root_id, "1")
            refreshed = eventually(lambda: atlas.json("search", "--root", root_id, "kind:git repo:. Repeat baseline")["hits"])
            assert refreshed[0]["state"] == "partial"
            assert not atlas.json("search", "--root", root_id, "kind:git half precision")["hits"]
            atlas.json("roots", "git-history", root_id, "20")
            eventually(lambda: atlas.json("search", "--root", root_id, "kind:git half precision")["hits"])
            notebook = base / "opt-in"
            notebook.mkdir()
            (notebook / "output.ipynb").write_bytes((root / "debug.ipynb").read_bytes())
            reply = atlas.json("roots", "add", "--notebook-outputs", "--workspace", "opt-in", notebook)
            output_id = reply["roots"][0]["id"]
            opt_in = eventually(lambda: atlas.json("search", "--root", output_id, "sensitive output token")["hits"])
            assert opt_in[0]["location"]["kind"] == "notebook_cell"
            assert not atlas.json("search", "--root", output_id, "dangerous markup")["hits"]
            if args.ocr_pack and args.ocr_runtime:
                stable = atlas.json("search", "--root", output_id, "sensitive output token")["hits"][0]
                revision = next(p["revision"] for p in atlas.json("status")["models"]["packs"] if p["name"] == "ocr")
                weights = atlas.directory / "data/devatlas/models/ocr" / revision / "eng.traineddata"
                weights.rename(weights.with_suffix(".disabled"))
                atlas.stop()
                atlas.start()
                eventually(lambda: atlas.json("search", "name:screen.png")["hits"][0]["state"] == "decoder_unavailable")
                assert atlas.json("hit", stable["id"])["hits"][0]["location"] == stable["location"]
                atlas.run("models", "import", "ocr", args.ocr_pack)
                atlas.stop()
                atlas.start()
                eventually(lambda: atlas.json("search", "CUDASCREEN TOKEN")["hits"])
                assert atlas.json("hit", stable["id"])["hits"]
                print("Verified targeted OCR reprocessing and unrelated locator stability")
            os.unlink(root / "report.pdf")
            assert atlas.run("resolve", hit["id"], check=False).returncode
            atlas.json("roots", "remove", root_id)
            assert not atlas.json("search", "Tensor conversion")["hits"]
            assert atlas.run("hit", commit["id"], check=False).returncode
    print("M2 locators verified for PDF, captions, notebooks, symbols, imports and Git, including stale-hit rejection")


if __name__ == "__main__":
    main()
