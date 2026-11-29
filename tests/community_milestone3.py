"""Offline CUDA incident walkthrough across the Community entry points."""
import argparse
import json
import subprocess
import tempfile
import time
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

from atlas_harness import Atlas, eventually
from mcp_milestone3 import Client


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--pipes", action="store_true")
    parser.add_argument("--ocr-pack", type=Path)
    parser.add_argument("--ocr-runtime", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="atlas-community-") as directory:
        base = Path(directory)
        project = base / "incident"
        project.mkdir()
        screenshot = base / "incident.png"
        page = Image.new("RGB", (860, 210), "white")
        font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", 55)
        ImageDraw.Draw(page).text((25, 56), "CUDA OUT OF MEMORY", fill="black", font=font)
        page.save(screenshot)
        (project / "inference.py").write_text(
            "def recover_cuda_memory():\n    return 'CUDA allocation recovered'\n")
        (project / "params.toml").write_text("batch_size = 1\n")
        git = ["/usr/bin/git", "-C", project]
        subprocess.run([*git, "init", "-q"], check=True)
        subprocess.run([*git, "add", "."], check=True)
        subprocess.run([*git, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.test",
                        "commit", "-qm", "Correct CUDA memory limit"], check=True)
        oid = subprocess.check_output([*git, "rev-parse", "HEAD"], text=True).strip()
        options = {}
        if args.ocr_runtime:
            options["DEVATLAS_TESSERACT_RUNTIME"] = str(args.ocr_runtime.resolve())
        with Atlas(base / "atlas", args.bin_dir, args.pipes, **options) as atlas:
            if args.ocr_pack:
                atlas.run("models", "import", "ocr", args.ocr_pack.resolve())
            root = atlas.add(project)
            atlas.wait(root)
            source_hits = atlas.json("search", "--root", root, "recover_cuda_memory")["hits"]
            assert any(hit["path"].endswith("inference.py") for hit in source_hits), source_hits
            assert eventually(lambda: any(
                event["kind"] == "commit" and event["source"]["oid"] == oid
                for event in atlas.json("timeline", root)["events"]))
            atlas.run("vault", "unlock")
            screenshot_id = atlas.json("capture", "import-screenshot", root, screenshot)
            images = atlas.json("vault", "search", root, "CUDA OUT OF MEMORY")
            assert any(h["id"] == screenshot_id for h in images), images
            assert atlas.json("vault", "hit", root, screenshot_id)["image_bytes_hex"].startswith("89504E47")
            atlas.run("run", "--root", root, "--capture", "terminal", "--artifacts", "on",
                      "--input", "params.toml", "--output", "checkpoint.txt", "--",
                      "/bin/sh", "-ec", 'printf "CUDA recorded terminal incident\\n"; cp params.toml checkpoint.txt; '
                      '"$1" artifact register output checkpoint.txt', "fixture", atlas.bin_dir / "devatlas")
            terminal = atlas.json("vault", "search", root, "CUDA recorded terminal incident")
            assert terminal and terminal[0]["kind"] == "terminal", terminal
            assert atlas.json("lineage", root, "checkpoint.txt")["producer_state"] == "observed"
            (project / "copy.toml").write_bytes((project / "params.toml").read_bytes())
            atlas.run("scan", "--root", root, "--wait")
            assert any({"params.toml","copy.toml"} <= {p["path"] for p in group["copies"]}
                       for group in atlas.json("storage", "review", root)["exact_groups"])
            snapshot = atlas.json("workspace", "capture", root, "CUDA incident")
            plan = atlas.json("restore", "plan", snapshot["id"], "--fresh", "reconstruction")
            assert plan["plan"]["conflict"] is None, plan
            started = time.monotonic()
            restore = atlas.json("restore", "apply", plan["plan"]["id"], "--approve", plan["hash"])
            assert restore["journal"]["state"] == "success"
            assert (project / "reconstruction" / "inference.py").read_bytes() == (project / "inference.py").read_bytes()
            print(f"Offline Git reconstruction took {time.monotonic() - started:.3f} s")
            events = atlas.json("timeline", root)["events"]
            assert {"commit","file","run","capture","snapshot","restore"} <= {event["kind"] for event in events}
            grant = atlas.json("mcp", "grant", "create", root, "10", "200", "--lineage")["id"]
            client = Client(atlas, grant)
            try:
                assert "result" in client.send("initialize", {"protocolVersion":"2025-11-25", "capabilities":{},
                    "clientInfo":{"name":"offline-incident","version":"1"}})
                client.send("notifications/initialized", {}, notify=True)
                result = client.tool("search_project", query="recover_cuda_memory")
                assert result["result"]["structuredContent"]["data"]["hits"], result
                private = client.tool("search_project", query="CUDA recorded terminal incident")
                assert "CUDA recorded terminal incident" not in json.dumps(private)
            finally:
                client.close()
            atlas.run("vault", "lock")
            print("Offline incident source, Git, terminal, screenshot, lineage, storage, restore and MCP verified")


if __name__ == "__main__":
    main()
