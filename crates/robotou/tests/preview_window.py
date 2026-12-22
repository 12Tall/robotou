"""Run under a graphical session or xvfb-run. Uses only synthetic documents."""
import io
import json
import subprocess
import os
import pathlib
import runpy
import time
from types import SimpleNamespace

from PIL import Image, ImageDraw, ImageFont

helper = pathlib.Path(__file__).parents[1] / "src/preview/window.py"
module = SimpleNamespace(**runpy.run_path(str(helper)))
Gtk, Gdk = module.Gtk, module.Gdk


def wait_for(predicate, timeout=6):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        while Gtk.events_pending():
            Gtk.main_iteration_do(False)
        if predicate():
            return
        time.sleep(.015)
    raise AssertionError("Timed out waiting for the expected frame")


def shot(name):
    width, height = view.window.get_size()
    pix = Gdk.pixbuf_get_from_window(view.window.get_window(), 0, 0, width, height)
    if out := os.environ.get("PREVIEW_TEST_SHOTS"):
        pix.savev(str(pathlib.Path(out) / (name + ".png")), "png", [], [])
    return Image.frombytes("RGB", (width, height), pix.get_pixels(), "raw", "RGB",
                           pix.get_rowstride(), 1)


def visible(name, color):
    frame = shot(name)
    return all(abs(x-y) < 8 for x, y in zip(frame.getpixel((frame.width//2, 240)), color))


def key(value):
    assert view.key(None, SimpleNamespace(keyval=value))


for body in (b'{"size":16777217}\n', b'{"size":2}\nx'):
    try:
        module.read_frame(io.BytesIO(body))
        raise AssertionError("invalid frame accepted")
    except (EOFError, ValueError):
        pass

view = module.Preview()
doc = b"""<style>
body{background:#ecf6f3;color:#153d3d;margin:9%;font-family:sans-serif}
h1{font-size:46px;letter-spacing:-2px;margin:12px 0}strong{color:#127669}
article{margin-top:80px;border-top:1px solid #aaccc2;padding:24px 0}
</style><strong>FIELD NOTES &nbsp; / &nbsp; 07</strong>
<h1>Along the coast</h1>Friday, 19 June &nbsp; &middot; &nbsp; 8 km
<article>Low tide &nbsp; 06:20 &nbsp; &nbsp; &nbsp; High tide &nbsp; 12:40</article>
<script>document.body.style.background='red'</script>"""
view.show("Coast.html", "text/html", doc)
wait_for(lambda: visible("html", (236, 246, 243)))
assert not view.web.get_settings().get_enable_javascript()
original = view.window.get_window()
img = Image.new("RGB", (740, 440), (37, 127, 182))
def diagram(image, title, number):
    draw = ImageDraw.Draw(image)
    draw.rectangle((0, 0, 740, 58), fill="#f8f6f0")
    draw.text((32, 21), "FIELD NOTES    /    COAST SURVEY", font=ImageFont.load_default(16), fill="#173a4c")
    draw.text((670, 21), number, font=ImageFont.load_default(16), fill="#173a4c")
    draw.text((32, 100), title, font=ImageFont.load_default(44), fill="white")
    for offset in (0, 18, 36, 54, 72):
        draw.line([(0, 320+offset), (184, 265+offset), (330, 303+offset),
                   (570, 242+offset), (740, 296+offset)], fill="white", width=2)
    return image


diagram(img, "Morning tide", "01")
png = io.BytesIO()
img.save(png, "PNG")
view.show("Blue.png", "image/png", png.getvalue())
wait_for(lambda: visible("image", (37, 127, 182)))
key(Gdk.KEY_plus)
assert view.zoom > 1
key(Gdk.KEY_0)
assert view.zoom == 1
pdf = io.BytesIO()
img.save(pdf, "PDF", save_all=True, append_images=[diagram(Image.new("RGB", img.size, (205, 76, 61)), "Evening tide", "02")])
view.show("Colors.pdf", "application/pdf", pdf.getvalue())
wait_for(lambda: view.pages == 2 and visible("pdf", (37, 127, 182)))
key(Gdk.KEY_Page_Down)
wait_for(lambda: visible("pdf2", (205, 76, 61)))
assert view.page == 2 and not view.next.get_sensitive()
view.window.resize(360, 500)
wait_for(lambda: view.window.get_size()[0] <= 360 and not view.title.get_visible())
try:
    wait_for(lambda: visible("narrow", (205, 76, 61))
             and shot("narrow").getpixel((5, 240))[0] < 50
             and view.canvas.get_allocated_width() <= 360)
except AssertionError:
    print("Widths", view.window.get_size(), view.canvas.get_allocated_width(),
          view.paper.get_allocated_width(), "scale", view.ratio)
    raise
key(Gdk.KEY_Page_Up)
view.show("broken.png", "image/png", b"broken")
wait_for(lambda: "Cannot" in view.message.get_text())
for _ in range(50):
    view.show("Blue.png", "image/png", png.getvalue())
view.show("Coast.html", "text/html", doc)
wait_for(lambda: not view.web.is_loading())
assert view.window.get_window() == original
assert view.stack.get_visible_child() == view.web
key(Gdk.KEY_Escape)
wait_for(lambda: not view.window.get_visible())
print("PASS HTML, image, PDF x2, zoom, 360 px, stale frames, reuse and Esc")


def window_id(name):
    tree = subprocess.check_output(["xwininfo", "-root", "-tree"])
    ids = [line.split()[0] for line in tree.splitlines() if name.encode() in line]
    assert len(ids) <= 1
    return ids[0] if ids else None


with subprocess.Popen(["/usr/bin/python3", "-I", "-u", "-c", helper.read_text(), "zh-CN"],
                      cwd="/", stdin=subprocess.PIPE) as child:
    first = None
    for label, mime, payload in [("Notes.html", "text/html", doc),
                                 ("Test.png", "image/png", png.getvalue()),
                                 ("Tides.pdf", "application/pdf", pdf.getvalue())]:
        frame = json.dumps(dict(name=label, mime=mime, size=len(payload))).encode()
        child.stdin.write(frame + b"\n" + payload)
        child.stdin.flush()
        wait_for(lambda: window_id(label))
        first = first or window_id(label)
        assert window_id(label) == first
    child.stdin.close()
    assert child.wait(timeout=5) == 0
    assert window_id("Tides.pdf") is None
print("PASS stdio framing, same X11 window, EOF cleanup")
