#!/usr/bin/env python3
"""Upgrade a real SQLite projection/catalog from the first M1 package."""

import argparse
import sqlite3
import subprocess
import tempfile
from pathlib import Path

from atlas_harness import Atlas, incident


def verify(previous, bin_dir, expected_version=2):
    with tempfile.TemporaryDirectory(prefix="atlas-upgrade-") as work:
        root = Path(work)
        original = root/"old"
        subprocess.run(["dpkg-deb", "-x", previous, original], check=True)
        source = incident(root/"repo")
        service = root/"service"
        with Atlas(service, original/"usr/bin", False) as legacy:
            root_id = legacy.add(source)
            legacy.wait(root_id)
            old = legacy.json("search", "--literal", "CUDA:0")["hits"][0]
        db = service/"data/devatlas/catalog.sqlite"
        legacy_index = service/"cache/devatlas/projection.sqlite"
        assert legacy_index.is_file()
        with sqlite3.connect(db) as catalog:
            version = catalog.execute("PRAGMA user_version").fetchone()[0]
            assert version == 1
            old_id = int(old["id"].split(".")[0])
            sha256 = catalog.execute("SELECT hash FROM revisions WHERE id=?", (old_id,)).fetchone()[0]
        with Atlas(service, bin_dir, False) as upgraded:
            status = upgraded.wait(root_id)
            assert status["roots"][0]["id"] == root_id
            assert not legacy_index.exists()
            hits = upgraded.json("search", "--literal", "CUDA:0")["hits"]
            assert len(hits) == 1 and int(hits[0]["id"].split(".")[0]) == old_id
            assert hits[0]["revision"] == old["revision"] + 1
            assert upgraded.run("hit", old["id"], check=False).returncode != 0
            with sqlite3.connect(db) as catalog:
                assert catalog.execute("PRAGMA user_version").fetchone()[0] == expected_version
                blake3, algorithm = catalog.execute(
                    "SELECT hash,hash_algorithm FROM revisions WHERE id=?", (old_id,)
                ).fetchone()
                assert len(blake3) == 32 and blake3 != sha256 and algorithm == "blake3"
    print("PASS legacy catalog and root migration, derived Tantivy rebuild, stable identity and BLAKE3 rehash")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--legacy-package", type=Path, required=True)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--expected-version", type=int, default=2)
    args = parser.parse_args()
    verify(args.legacy_package, args.bin_dir, args.expected_version)
