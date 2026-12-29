"""Exercise the Linux WebView subprocess protocol on X11 or headless Sway."""
import json
import os
from pathlib import Path
import subprocess
import select
import time
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[3]
BIN = Path(sys.argv[1]).resolve()


def live(env, source, checks):
    with subprocess.Popen([BIN, "__render_v1", "html-live", "1024", "680", "1"],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=env) as child:
        def frame(events=None):
            data = (len(source).to_bytes(4, "little") + source if events is None
                    else json.dumps(events).encode() + b"\n")
            child.stdin.write(data)
            child.stdin.flush()
            assert select.select([child.stdout], [], [], 12)[0], "WebView did not respond"
            header = child.stdout.readline()
            if header == b"\n":
                return {}, b""
            info = json.loads(header)
            frame.resume = info.get("resume")
            assert (info["width"], info["height"]) == (1024, 680), info
            pixels = child.stdout.read(1024 * 680 * 4)
            assert len(pixels) == 1024 * 680 * 4
            return info["anchors"], pixels

        def click(x, y):
            frame([{"t":"down", "x":x, "y":y}])
            return frame([{"t":"up", "x":x, "y":y}])

        try:
            checks(frame, click)
            child.stdin.close()
            assert child.wait(timeout=5) == 0
        finally:
            if child.poll() is None:
                child.kill()


def interactive(env):
    source = b"""<style>body{margin:0}button,input{display:block;width:200px;height:90px}
        body{height:2400px;background:#ff8888}</style>
        <button onclick="this.id='clicked';document.body.style.background='#33bb77'">go</button>
        <input oninput="this.id='typed-'+this.value">
        <input type="range" min="0" max="100" onchange="if(+this.value>75)this.id='dragged'">
        <script>
          if(!window.ipc) document.body.id='isolated';
          onscroll=()=>{if(scrollY>100)document.body.id='scrolled'};
        </script>"""

    def checks(frame, click):
        assert 'isolated' in frame()[0]
        anchors, pixels = click(55, 48)
        assert 'clicked' in anchors and bytes.fromhex("33bb77ff") in pixels, anchors
        click(58, 120)
        anchors, _ = frame([{"t":"key", "key":k} for k in "eij"] + [{"t":"paste","text":"测试"}])
        assert 'typed-eij测试' in anchors, anchors
        for action, x in [("down", 30), ("move", 120), ("up", 180)]:
            anchors, _ = frame([{"t":action, "x":x, "y":230}])
        assert "dragged" in anchors, anchors
        frame([{"t":"wheel","x":350,"y":300,"dy":450,"dx":0}])
        time.sleep(.2)
        anchors, _ = frame([{"t":"blur"}])
        assert "scrolled" in anchors and anchors["clicked"] == 0, anchors
        for _ in range(8):
            time.sleep(.12)
            if frame([]) == ({}, b""):
                break
        else:
            raise AssertionError("static document kept emitting pixels")

    live(env, source, checks)

    form = """<style>body{margin:0;height:2600px}input{display:block;height:64px;box-sizing:border-box;margin:0}button{height:46px}</style>
        <input id="topic"><input type="password"><input autocomplete="off">
        <input type="checkbox"><button onclick="if(topic.value==='abc测试' &&
          document.querySelector('[type=checkbox]').checked && !window.changed)
          this.id='restored'">check</button>
        <script>oninput=()=>window.changed=true</script>""".encode()
    saved = None

    def edit(frame, click):
        nonlocal saved
        frame()
        for y, text in [(30, "abc测试"), (95, "private"), (165, "excluded")]:
            click(12, y)
            frame([{"t":"paste", "text":text}])
        click(6, 224)
        frame([{"t":"jump","y":450}])
        saved = frame.resume
        assert "private" not in saved and "excluded" not in saved
        assert json.loads(saved)[1] == 450 and len(json.loads(saved)[2]) == 2

    def reopen(frame, click):
        frame()
        assert frame.resume is None
        frame([{"t":"restore","saved":saved}])
        assert json.loads(frame.resume) == json.loads(saved)
        frame([{"t":"jump","y":0}])
        assert 'restored' in click(16, 277)[0]

    live(env, form, edit)
    live(env, form, reopen)

    panel = b"""<style>body{margin:0}section{overflow:auto;width:260px;height:140px}
        div{height:800px;width:720px}</style><main id="page">
        <section id="pane"><div></div></section></main>"""

    def scroll_panel(frame, click):
        nonlocal saved
        frame()
        frame([{"t":"wheel","x":64,"y":60,"dy":240,"dx":120}])
        saved = frame.resume
        assert json.loads(saved)[3] == [["pane", ["SECTION", "page", ""], 120, 240]]

    def restore_panel(frame, click):
        frame()
        frame([{"t":"restore","saved":saved}])
        assert json.loads(frame.resume) == json.loads(saved)

    def changed_panel(frame, click):
        frame()
        frame([{"t":"restore","saved":saved}])
        assert not json.loads(frame.resume)[3]

    live(env, panel, scroll_panel)
    live(env, panel, restore_panel)
    live(env, panel.replace(b'page', b'changed'), changed_panel)
    live(env, panel + b'<div id="pane"></div>', changed_panel)

    # Probe the real prototype without hard-coding the browser's font metrics.
    prototype = (ROOT / "docs/architecture/workspace-ux.html").read_bytes()
    probe = b"""<script>
        const probeButton = document.getElementById('contrast');
        const probeRect = probeButton.getBoundingClientRect();
        document.body.id = 'hit-' + Math.floor(probeRect.x+probeRect.width/2)
            + '-' + Math.floor(probeRect.y+probeRect.height/2);
        probeButton.addEventListener('click',()=>{
            document.body.id = document.body.classList.contains('contrast') ? 'high' : 'normal';
        });
        </script>"""

    def prototype_checks(frame, click):
        anchors, _ = frame()
        position = next(name for name in anchors if name.startswith("hit-"))
        _, x, y = position.split("-")
        assert "high" in click(int(x), int(y))[0]
        assert "normal" in click(int(x), int(y))[0]

    live(env, prototype + probe, prototype_checks)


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

    interactive(env)
    css = (ROOT / "crates/robotou/src/preview/markdown.css").read_bytes()
    data = b"<style>" + css + b"</style><article><h1>Heading</h1></article>"
    info, pixels = render(data, width=795)
    assert "heading" in info["anchors"]
    assert pixels[3::4].count(0) > len(pixels) // 8
    assert any(0 < a < 255 for a in pixels[3::4])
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
    target = "https://example.test/meeting?key=" + "x" * 512
    link = render(f'<a href="{target}">Open meeting</a>'.encode())[0]["links"][0]
    assert link["href"] == target and link["w"] > 0 and link["h"] > 0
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
