"""Exercise the Linux WebView subprocess protocol on X11 or headless Sway."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[3]
BIN = Path(sys.argv[1]).resolve()


def check(env):
    env = dict(env, ROBOTOU_PREVIEW_PYTHON="/usr/bin/false", ROBOTOU_MEMO_PYTHON="/usr/bin/false",
               GDK_SCALE="1", GDK_DPI_SCALE="1", GIO_USE_VFS="local")

    def render(data, kind="html", page=1, width=1024):
        result = subprocess.run([BIN, "__render_v1", kind, str(width), "680", str(page)],
                                input=data, stdout=subprocess.PIPE, env=env, check=True, timeout=30)
        header, pixels = result.stdout.split(b"\n", 1)
        info = json.loads(header)
        assert info["width"] == width and len(pixels) == width * info["height"] * 4, (width, info["width"], info["height"], len(pixels))
        assert len(pixels) <= 64_000_000
        return info, pixels

    css = (ROOT / "crates/robotou/src/preview/markdown.css").read_bytes()
    data = b"<style>" + css + b"</style><article><h1>Heading</h1></article>"
    info, pixels = render(data, width=795)
    assert "heading" in info["anchors"]
    assert pixels.count(bytes.fromhex("10161fff")) > len(pixels) // 8
    assert bytes.fromhex("f4f8ffff") in pixels

    # Deliberately omit the static fallback image. Only Canvas can draw the sunset.
    data = (ROOT / "docs/architecture/workspace-ux.html").read_bytes()
    for kind in ("html-js", "html"):
        _, pixels = render(data, kind)
        warm = sum(r > 175 and r > g + 25 and g > b + 12
                   for r, g, b in zip(pixels[::4], pixels[1::4], pixels[2::4]))
        assert (warm > 400 if kind == "html-js" else warm < 300), (kind, warm)

    data = b"""<h1>Static</h1><script>
        if (!window.ipc) document.querySelector('h1').innerText='Rendered';
        </script>"""
    assert "rendered" in render(data, "html-js")[0]["anchors"]
    assert "static" in render(data)[0]["anchors"]
    data = (b'<a href="#last">begin</a>' + b'<p>line</p>' * 1000 +
            b'<h1 id="last">Last</h1><a href="#last">end</a>')
    first, _ = render(data, width=480)
    assert first["pages"] > 1
    last, _ = render(data, page=first["pages"], width=480)
    assert first["links"][0]["anchor"] == last["anchors"]["last"] > first["height"]
    assert last["links"][-1]["y"] < last["height"]
    print("Wry theme, Canvas, script toggle, IPC isolation, pagination and anchors passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        if "--wayland" in sys.argv:
            from desktop_calendar_wayland import headless_sway
            with headless_sway(Path(tmp), "") as (env, sample):
                check(dict(env, GDK_BACKEND="wayland"))
        else:
            check(dict(os.environ, HOME=tmp))
