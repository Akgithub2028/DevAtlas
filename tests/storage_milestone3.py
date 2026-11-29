"""Verify duplicate evidence, checked Trash moves, and non-overwriting recovery."""
import argparse
import os
import tempfile
from pathlib import Path

from PIL import Image

from atlas_harness import Atlas


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--pipes", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="atlas-storage-") as directory:
        base = Path(directory)
        project = base / "project"
        project.mkdir()
        for path, contents in {
            "keeper.txt":"retained version", "duplicate.txt":"retained version",
            "move-second.txt":"retained version", "other.txt":"unrelated bytes!",
        }.items():
            (project / path).write_text(contents)
        os.link(project / "keeper.txt", project / "hardlink.txt")
        for path in ["sparse.txt", "sparse-copy.txt"]:
            with (project / path).open("wb") as handle:
                handle.truncate(256 * 1024)
        # Similar luminance ordering, distinct bytes.
        for name, offset in [("screen.png", 0), ("screen-variant.png", 5)]:
            image = Image.new("L", (64, 54))
            image.putdata([(x * 3 + y + offset) % 256 for y in range(54) for x in range(64)])
            image.save(project / name)
        (project / "model.ckpt").write_text("synthetic checkpoint")
        (project / "object.o").write_text("synthetic build output")
        atlas = Atlas(base / "atlas", args.bin_dir, args.pipes).start()
        try:
            root = atlas.add(project)
            atlas.wait(root)
            report = atlas.json("storage", "review", root)
            assert any(item["path"] == "model.ckpt" for item in report["candidates"]), report
            assert any(item["path"] == "object.o" for item in report["candidates"]), report
            if not args.pipes:
                assert any(set(pair["paths"]) == {"screen.png", "screen-variant.png"}
                           for pair in report["screenshot_variants"]), report
            groups = report["exact_groups"]
            groups = [{item["path"]:item for item in group["copies"]} for group in groups]
            duplicates = next(group for group in groups if "keeper.txt" in group)
            assert set(duplicates) == {"keeper.txt", "duplicate.txt", "move-second.txt", "hardlink.txt"}
            assert duplicates["hardlink.txt"]["hardlinks"] == 2
            sparse = next(group for group in groups if "sparse.txt" in group)
            assert sparse["sparse-copy.txt"]["allocated_bytes"] < 256 * 1024
            assert atlas.run("storage", "plan", root, "keeper.txt", "other.txt", check=False).returncode != 0
            atlas.run("run", "--root", root, "--input", "hardlink.txt", "--", "/bin/true")
            assert atlas.run("storage", "plan", root, "keeper.txt", "hardlink.txt", check=False).returncode != 0
            review = atlas.json("storage", "plan", root, "keeper.txt", "duplicate.txt", "move-second.txt")["review"]
            plan_id, approval = review["plan"]["id"], review["hash"]
            assert atlas.run("storage", "apply", plan_id, "--approve", "wrong", check=False).returncode != 0
            (project / "move-second.txt").write_text("changed by user")
            result = atlas.json("storage", "apply", plan_id, "--approve", approval)
            assert result["review"]["journal"] == ["trashed", "conflict"], result
            assert result["data_bytes_reclaimed"] == 0
            assert not (project / "duplicate.txt").exists()
            assert (project / "move-second.txt").read_text() == "changed by user"
            (project / "duplicate.txt").write_text("new user file")
            assert atlas.run("storage", "restore", plan_id, "--approve", approval, check=False).returncode != 0
            assert (project / "duplicate.txt").read_text() == "new user file"
            (project / "duplicate.txt").unlink()
            restored = atlas.json("storage", "restore", plan_id, "--approve", approval)
            assert restored["review"]["journal"][0] == "restored"
            assert (project / "duplicate.txt").read_text() == "retained version"
        finally:
            atlas.stop()


if __name__ == "__main__":
    main()
