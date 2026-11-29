"""Milestone 2 normal-entry-point fixture and assertions."""
import argparse
import os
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
        (root / "broken.pdf").write_bytes(b"invalid")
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
            broken = eventually(lambda: atlas.json("search", "name:broken.pdf")["hits"])
            assert broken[0]["state"] == "decode_failed", broken
            assert atlas.json("status")["enrichment_partial"] >= 1
            os.unlink(root / "report.pdf")
            assert atlas.run("resolve", hit["id"], check=False).returncode
            atlas.json("roots", "remove", root_id)
            assert not atlas.json("search", "Tensor conversion")["hits"]
    print("M2 PDF extraction, typed page resolution, decoder failure and stale hit verified")


if __name__ == "__main__":
    main()
