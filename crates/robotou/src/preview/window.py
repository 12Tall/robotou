"""Read-only Linux preview companion. One JSON line and exactly size bytes per file."""
import io
import json
import os
import subprocess
import sys
import threading
from concurrent.futures import ThreadPoolExecutor

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
gi.require_version("WebKit2", "4.1")
from gi.repository import Gdk, GdkPixbuf, GLib, Gtk, Pango, WebKit2
from PIL import Image, ImageOps

LIMIT = 16 << 20
POLICY = ("default-src 'none'; style-src 'unsafe-inline'; img-src data:; "
          "font-src data:; base-uri 'none'; form-action 'none'")
STYLE = b"""
window, #bar {background:#192431; color:#edf4fa;}
#bar {padding:7px 9px;}
#bar button {background:#293847; color:#edf4fa; border:0; box-shadow:none;
             text-shadow:none; padding:2px 6px; min-width:18px; min-height:26px;}
#bar button:hover {background:#40586a;}
#bar button:disabled {color:#8293a5;}
#kind {color:#7de2ca; font-weight:bold; padding:0 6px;}
#page {font-feature-settings:"tnum"; padding:0 3px;}
#paper, #paper viewport {background:#101822;}
"""


def tr(en, zh):
    return zh if sys.argv[1:2] == ["zh-CN"] else en


def read_frame(stream):
    line = stream.readline(8193)
    if not line:
        return None
    if len(line) > 8192:
        raise ValueError()
    header = json.loads(line)
    size = header["size"]
    if not 0 <= size <= LIMIT:
        raise ValueError()
    data = stream.read(size)
    if len(data) != size:
        raise EOFError()
    return header["name"], header["mime"], data


def poppler(program, data, *args):
    return subprocess.run(
        ["/usr/bin/" + program, *args, "-"], input=data, stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL, check=True, timeout=12, env={"LC_ALL": "C"}
    ).stdout


def decode(data, page, pages):
    if page:
        if not pages:
            info = poppler("pdfinfo", data)
            pages = next(int(line.split()[1]) for line in info.splitlines()
                         if line.startswith(b"Pages:"))
        data = poppler("pdftoppm", data, "-f", str(page), "-l", str(page),
                       "-scale-to", "2200", "-singlefile", "-png")
    with Image.open(io.BytesIO(data), formats=("JPEG", "PNG", "GIF", "WEBP", "BMP")) as img:
        if img.width * img.height > 32000000:
            raise ValueError()
        image = ImageOps.exif_transpose(img).convert("RGBA")
        return image.size, GLib.Bytes.new(image.tobytes()), pages


def html_view():
    view = WebKit2.WebView.new_with_context(WebKit2.WebContext.new_ephemeral())
    settings = view.get_settings()
    settings.set_enable_javascript(False)
    settings.set_enable_javascript_markup(False)
    settings.set_allow_file_access_from_file_urls(False)
    settings.set_enable_dns_prefetching(False)
    settings.set_enable_html5_local_storage(False)
    settings.set_enable_media(False)
    view.connect("context-menu", lambda *_: True)

    def policy(_, decision, kind):
        if kind == WebKit2.PolicyDecisionType.RESPONSE:
            return False
        action = decision.get_navigation_action()
        if (kind == WebKit2.PolicyDecisionType.NAVIGATION_ACTION
                and action.get_navigation_type() == WebKit2.NavigationType.OTHER
                and action.get_request().get_uri() == "about:blank"):
            return False
        decision.ignore()
        return True

    view.connect("decide-policy", policy)
    return view


class Preview:
    def __init__(self):
        self.worker = ThreadPoolExecutor(max_workers=1)
        self.pending = None
        self.generation = 0
        self.page = self.pages = 0
        self.zoom = 1.0
        self.picture = None
        self.window = Gtk.Window(title="Robotou")
        self.window.set_default_size(920, 680)
        self.window.set_focus_on_map(False)
        self.window.connect("destroy", lambda *_: Gtk.main_level() and Gtk.main_quit())
        self.window.connect("key-press-event", self.key)
        self.window.connect("scroll-event", self.scroll)
        css = Gtk.CssProvider()
        css.load_from_data(STYLE)
        Gtk.StyleContext.add_provider_for_screen(
            self.window.get_screen(), css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)
        layout = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        self.window.add(layout)
        bar = Gtk.Box(spacing=5, name="bar")
        layout.pack_start(bar, False, False, 0)
        self.kind = Gtk.Label(name="kind")
        bar.add(self.kind)
        self.title = Gtk.Label(xalign=0, ellipsize=Pango.EllipsizeMode.MIDDLE)
        bar.pack_start(self.title, True, True, 0)

        def button(label, tip, callback):
            item = Gtk.Button(label=label, tooltip_text=tip)
            item.connect("clicked", lambda _: callback())
            bar.add(item)
            return item

        self.prev = button("‹", tr("Previous page", "上一页") + "  PgUp", lambda: self.turn(-1))
        self.counter = Gtk.Label(name="page")
        bar.add(self.counter)
        self.next = button("›", tr("Next page", "下一页") + "  PgDn", lambda: self.turn(1))
        button("−", tr("Zoom out", "缩小") + "  −", lambda: self.scale(-1))
        self.fit = button("100%", tr("Reset zoom", "重置缩放") + "  0", lambda: self.scale(0))
        button("+", tr("Zoom in", "放大") + "  +", lambda: self.scale(1))
        button("×", tr("Close", "关闭") + "  Esc", self.window.close)

        self.stack = Gtk.Stack()
        layout.pack_start(self.stack, True, True, 0)
        self.message = Gtk.Label(wrap=True, justify=Gtk.Justification.CENTER)
        self.stack.add(self.message)
        self.paper = Gtk.ScrolledWindow(name="paper")
        self.canvas = Gtk.DrawingArea()
        self.canvas.connect("draw", self.paint)
        self.paper.add(self.canvas)
        self.paper.connect("size-allocate", lambda *_: GLib.idle_add(self.layout))
        self.paper.connect("scroll-event", self.scroll)
        self.stack.add(self.paper)
        self.web = html_view()
        self.web.connect("scroll-event", self.scroll)
        self.stack.add(self.web)
        self.window.connect("size-allocate", self.compact)
        layout.show_all()

    def compact(self, _, rect):
        self.kind.set_visible(rect.width >= 500)
        self.title.set_visible(rect.width >= 420)

    def show(self, name, mime, data):
        self.generation += 1
        if self.pending:
            self.pending.cancel()
        self.window.set_title(name + "  ·  Robotou")
        self.title.set_text(name)
        self.kind.set_text(mime.split("/")[-1].upper())
        self.page = int(mime == "application/pdf")
        self.pages = 0
        self.data = data
        self.picture = None
        self.zoom = 1.0
        self.fit.set_label("100%")
        self.web.set_zoom_level(1)
        self.web.stop_loading()
        for item in (self.prev, self.next, self.counter):
            item.set_visible(bool(self.page))
        if mime == "text/html":
            prefix = ('<!doctype html><meta charset="utf-8">'
                      '<meta http-equiv="Content-Security-Policy" content="' + POLICY + '">')
            self.web.load_html(prefix + data.decode("utf-8", "replace").replace("\0", ""), None)
            self.stack.set_visible_child(self.web)
        else:
            self.web.load_html("", None)
            self.render()
        self.window.show()
        return False

    def render(self):
        self.message.set_text(tr("Loading…", "加载中…"))
        self.stack.set_visible_child(self.message)
        self.counter.set_text(str(self.page))
        self.prev.set_sensitive(False)
        self.next.set_sensitive(False)
        generation = self.generation
        self.pending = self.worker.submit(decode, self.data, self.page, self.pages)
        self.pending.add_done_callback(lambda f: GLib.idle_add(self.ready, generation, f))

    def ready(self, generation, future):
        if generation != self.generation:
            return False
        try:
            (w, h), pixels, self.pages = future.result()
        except FileNotFoundError:
            self.message.set_text(tr("Install poppler-utils for PDFs.", "预览 PDF 请安装 poppler-utils。"))
            return False
        except Exception:
            self.message.set_text(tr("Cannot display this file.", "无法显示该文件。"))
            return False
        self.picture = GdkPixbuf.Pixbuf.new_from_bytes(
            pixels, GdkPixbuf.Colorspace.RGB, True, 8, w, h, w * 4)
        self.counter.set_text(f"{self.page} / {self.pages}")
        self.prev.set_sensitive(self.page > 1)
        self.next.set_sensitive(self.page < self.pages)
        self.stack.set_visible_child(self.paper)
        self.paper.get_vadjustment().set_value(0)
        self.paper.get_hadjustment().set_value(0)
        self.layout()
        return False

    def layout(self):
        rect = self.paper.get_allocation()
        if self.picture is None:
            return
        w, h = self.picture.get_width(), self.picture.get_height()
        fit = max(1, rect.width - 32) / w
        if not self.page:
            fit = min(1, fit, max(1, rect.height - 32) / h)
        self.ratio = fit * self.zoom
        # Let the viewport allocate the fitted axis, even during a large shrink.
        width = int(w * self.ratio) if self.zoom > 1 else -1
        height = int(h * self.ratio) if self.page or self.zoom > 1 else -1
        self.canvas.set_size_request(width, height)
        self.canvas.queue_draw()

    def paint(self, canvas, cr):
        if self.picture is None:
            return
        w, h = self.picture.get_width(), self.picture.get_height()
        cr.translate((canvas.get_allocated_width() - w * self.ratio) / 2,
                     (canvas.get_allocated_height() - h * self.ratio) / 2)
        cr.scale(self.ratio, self.ratio)
        Gdk.cairo_set_source_pixbuf(cr, self.picture, 0, 0)
        cr.paint()

    def turn(self, delta):
        if self.stack.get_visible_child() == self.paper and 1 <= self.page + delta <= self.pages:
            self.page += delta
            self.render()

    def scale(self, direction):
        self.zoom = min(4, max(.25, self.zoom * 1.2 ** direction)) if direction else 1.0
        self.fit.set_label(f"{self.zoom:.0%}")
        self.web.set_zoom_level(self.zoom)
        self.layout()

    def key(self, _, event):
        if event.keyval == Gdk.KEY_Escape:
            self.window.close()
        elif event.keyval in (Gdk.KEY_plus, Gdk.KEY_equal, Gdk.KEY_KP_Add):
            self.scale(1)
        elif event.keyval in (Gdk.KEY_minus, Gdk.KEY_KP_Subtract):
            self.scale(-1)
        elif event.keyval == Gdk.KEY_0:
            self.scale(0)
        elif self.page and event.keyval in (Gdk.KEY_Page_Down, Gdk.KEY_Page_Up):
            self.turn(1 if event.keyval == Gdk.KEY_Page_Down else -1)
        else:
            return False
        return True

    def scroll(self, _, event):
        if not event.state & Gdk.ModifierType.CONTROL_MASK:
            return False
        up = event.direction == Gdk.ScrollDirection.UP or event.get_scroll_deltas()[2] < 0
        self.scale(1 if up else -1)
        return True


def receive(preview):
    # Backpressure also bounds queued images when the UI is busy.
    done = threading.Event()

    def deliver(frame):
        try:
            return preview.show(*frame)
        finally:
            done.set()

    try:
        while (frame := read_frame(sys.stdin.buffer)) is not None:
            done.clear()
            GLib.idle_add(deliver, frame)
            done.wait()
    finally:
        GLib.idle_add(Gtk.main_quit)


if __name__ == "__main__":
    preview = Preview()
    threading.Thread(target=receive, args=(preview,), daemon=True).start()
    Gtk.main()
    # Do not wait for a blocked stdin reader or an obsolete PDF job.
    os._exit(0)
