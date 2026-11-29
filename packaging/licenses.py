#!/usr/bin/env python3
"""Build a reproducible inventory and collect notices for the resolved Linux crates."""

import json
import shutil
import sys
from pathlib import Path


def notices(root):
    for pattern in ("LICENSE*", "LICENCE*", "COPYING*", "NOTICE*"):
        for entry in sorted(root.glob(pattern)):
            if entry.is_file() and not entry.is_symlink():
                yield entry
            elif entry.is_dir() and not entry.is_symlink():
                for child in sorted(entry.rglob("*")):
                    if child.is_file() and not child.is_symlink():
                        yield child


def main():
    output = Path(sys.argv[1])
    metadata = json.load(sys.stdin)
    resolved = {node["id"] for node in metadata["resolve"]["nodes"]}
    rows = []
    for package in sorted(metadata["packages"], key=lambda item: (item["name"], item["version"])):
        if package["id"] not in resolved or package["source"] is None:
            continue
        name = f'{package["name"]}-{package["version"]}'
        root = Path(package["manifest_path"]).parent
        files = list(notices(root))
        if package["license_file"]:
            files.append(root/package["license_file"])
        license_label = package["license"] or package["license_file"]
        if not license_label:
            raise SystemExit(f"Missing license declaration for {name}")
        for source in set(files):
            relative = source.resolve().relative_to(root.resolve())
            destination = output/name/relative
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, destination)
        rows.append(f"{name}\t{license_label}\t{package['source']}")
    output.mkdir(parents=True, exist_ok=True)
    (output/"inventory.tsv").write_text("Package\tSPDX expression or file\tSource\n" + "\n".join(rows) + "\n")
    print(f"Packaged license inventory for {len(rows)} locked dependencies")


if __name__ == "__main__":
    main()
