"""Verify the packaged native renderer, using only the Python standard library."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def pdf():
    content = b"1 0 0 rg 0 0 150 100 re f"
    parts = [b"<< /Type /Catalog /Pages 2 0 R >>",
             b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
             b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources <<>> /Contents 4 0 R >>",
             b"<< /Length %d >>\nstream\n%s\nendstream" % (len(content), content)]
    data = bytearray(b"%PDF-1.4\n")
    xref = b"xref\n0 5\n0000000000 65535 f \n"
    for i, part in enumerate(parts, 1):
        xref += b"%010d 00000 n \n" % len(data)
        data += b"%d 0 obj\n%s\nendobj\n" % (i, part)
    return bytes(data) + xref + b"trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n" % len(data)


def check(binary, home):
    def render(kind, source):
        result = subprocess.run([binary, "__render_v1", kind, "640", "400", "1"],
                                input=source, stdout=subprocess.PIPE, timeout=40, check=True,
                                env=dict(os.environ, ROBOTOU_HOME=home, ROBOTOU_PREVIEW_PYTHON="disabled"))
        header, pixels = result.stdout.split(b"\n", 1)
        info = json.loads(header)
        assert 639 <= info["width"] <= 641 and len(pixels) == info["width"] * info["height"] * 4
        return info, pixels

    html = b"""<!doctype html><body style="background:#336699"><h1>Static</h1>
        <a href="other.md">Open</a><script>document.querySelector("h1").textContent="Rendered";</script>"""
    for kind, title in (("html", "static"), ("html-js", "rendered")):
        info, pixels = render(kind, html)
        assert title in info["anchors"] and info["links"][0]["href"] == "other.md", info
        # Allow small differences from display profile conversion.
        r, g, b, a = pixels[4 * (200 * info["width"] + 100):][:4]
        assert b > g > r and a == 255, (kind, r, g, b, a)
        print(kind, title, info["width"], info["height"])
    info, pixels = render("pdf", pdf())
    assert info["pages"] == 1 and abs(info["height"] - 320) <= 1
    assert pixels[4 * 10000:4 * 10001] == bytes([255, 0, 0, 255])
    if Path("/usr/bin/pdftocairo").is_file():
        assert pixels[-1] == 0, "unpainted PDF paper should reveal the desktop background"
    print("PDF pixels and document links passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as folder:
        check(Path(sys.argv[1]).resolve(), folder)
