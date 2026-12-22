"""Isolated HTML/PDF rasterizer. Input is one bounded document; output is JSON + RGBA."""
import json
import os
import math
import re
import shutil
import subprocess
import sys

MAX_PIXELS = 16_000_000
POLICY = ("default-src 'none'; style-src 'unsafe-inline'; img-src data:; "
          "font-src data:; base-uri 'none'; form-action 'none'; connect-src 'none'; "
          "media-src 'none'; object-src 'none'; frame-src 'none'")


def header(width, height, pages):
    if width < 1 or height < 1 or width * height > MAX_PIXELS:
        raise ValueError("invalid image")
    sys.stdout.buffer.write((json.dumps({"width": width, "height": height, "pages": pages}) + "\n").encode())


def emit(width, height, pages, rgba):
    if len(rgba) != width * height * 4:
        raise ValueError("invalid image")
    header(width, height, pages)
    sys.stdout.buffer.write(rgba)
    sys.stdout.buffer.flush()


def pdf(data, width, page):
    ppm = shutil.which("pdftoppm")
    info = shutil.which("pdfinfo")
    if not ppm or not info or sys.platform != "linux":
        return pdfium(data, width, page)
    result = subprocess.run([info, "-f", str(page), "-l", str(page), "-"],
                            input=data, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                            timeout=12, env={"LC_ALL": "C"}, check=True)
    pages, longest = 0, width
    # Render at the actual pane width, while bounding both dimensions even for
    # unusual aspect ratios. Respect mixed page orientations within one file.
    for line in result.stdout.splitlines():
        fields = line.split()
        if line.startswith(b"Pages:"):
            pages = int(fields[1])
        elif line.startswith(b"Page ") and b"size:" in fields:
            at = fields.index(b"size:")
            w, h = float(fields[at + 1]), float(fields[at + 3])
            if w > 0 and h > 0:
                longest = round(width * max(w, h) / w)
    if not 1 <= page <= pages:
        raise ValueError("page unavailable")
    result = subprocess.run(
        [ppm, "-f", str(page), "-l", str(page), "-singlefile", "-scale-to",
         str(min(3900, max(64, longest))), "-"],
        input=data, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=20,
        env={"LC_ALL": "C"}, check=True)
    raw = result.stdout
    at = 0
    tokens = []
    while len(tokens) < 4:
        while at < len(raw) and raw[at] in b" \t\r\n":
            at += 1
        start = at
        while at < len(raw) and raw[at] not in b" \t\r\n":
            at += 1
        tokens.append(raw[start:at])
    if tokens[0] != b"P6" or tokens[3] != b"255" or at >= len(raw):
        raise ValueError("invalid ppm")
    at += 1
    w, h = int(tokens[1]), int(tokens[2])
    rgb = memoryview(raw)[at:]
    if w * h > MAX_PIXELS or len(rgb) != w * h * 3:
        raise ValueError("oversized ppm")
    header(w, h, pages)
    # Convert a strip at a time instead of expanding the entire RGB page.
    for start in range(0, len(rgb), 3 * 65536):
        block = bytes(rgb[start:start + 3 * 65536])
        rgba = bytearray(b"\xff" * (len(block) // 3 * 4))
        for channel in range(3):
            rgba[channel::4] = block[channel::3]
        sys.stdout.buffer.write(rgba)
    sys.stdout.buffer.flush()


def pdfium(data, width, page):
    import pypdfium2 as pdfium
    with pdfium.PdfDocument(data) as document:
        count = len(document)
        item = document[max(0, min(page, count) - 1)]
        w, h = item.get_size()
        scale = min(width / w, 3900 / max(w, h))
        if not math.isfinite(scale) or scale <= 0 or math.ceil(w * scale) * math.ceil(h * scale) > MAX_PIXELS:
            raise ValueError("invalid PDF page")
        bitmap = item.render(scale=scale, rev_byteorder=True,
                             force_bitmap_format=pdfium.raw.FPDFBitmap_BGRA)
        emit(bitmap.width, bitmap.height, count, memoryview(bitmap.buffer).cast("B"))


def rich_text(data, width):
    # A portable, static HTML subset. Never let the default loader open a URL or path.
    os.environ["QT_QPA_PLATFORM"] = "offscreen"
    from PyQt6.QtGui import QGuiApplication, QTextDocument, QImage, QPainter

    class Document(QTextDocument):
        def loadResource(self, kind, url):
            return QImage()

    app = QGuiApplication([])
    doc = Document()
    doc.setHtml(data.decode("utf-8", "replace"))
    doc.setTextWidth(width)
    height = max(1, math.ceil(doc.size().height()))
    if width * height > MAX_PIXELS:
        raise ValueError("document is too tall")
    picture = QImage(width, height, QImage.Format.Format_RGBA8888)
    picture.fill(0xffffffff)
    painter = QPainter(picture)
    doc.drawContents(painter)
    painter.end()
    bits = picture.constBits()
    bits.setsize(picture.sizeInBytes())
    emit(width, height, 0, memoryview(bits))


def simple_html(data):
    # Only use the static text subset automatically for small, unstyled markup.
    # A new tag, inline styles or images keep the full browser layout.
    if len(data) > 1024 * 1024:
        return False
    return not re.search(
        br"<(?!/?(?:html|head|body|title|p|br|hr|h[1-6]|b|strong|u|i|em|s|pre|code|"
        br"blockquote|ol|ul|li|div|span|a)\s*/?>|!doctype\s+html\s*>)",
        data, re.IGNORECASE)


def html(data, width, viewport_height):
    mode = os.environ.get("ROBOTOU_HTML_RENDERER", "auto").lower()
    if mode == "qt":
        return rich_text(data, width)
    if sys.platform != "linux" or not (os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY")):
        return rich_text(data, width)
    if mode == "auto" and simple_html(data):
        try:
            return rich_text(data, width)
        except ImportError:
            pass
    try:
        import gi
        gi.require_foreign("cairo")
        gi.require_version("Gtk", "3.0")
        gi.require_version("WebKit2", "4.1")
        from gi.repository import GLib, Gtk, WebKit2
    except (ImportError, ValueError):
        return rich_text(data, width)

    context = WebKit2.WebContext.new_ephemeral()
    context.set_cache_model(WebKit2.CacheModel.DOCUMENT_VIEWER)
    view = WebKit2.WebView.new_with_context(context)
    settings = view.get_settings()
    # Rendering a one-off offscreen document does not need a GPU compositor.
    settings.set_hardware_acceleration_policy(WebKit2.HardwareAccelerationPolicy.NEVER)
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
    window = Gtk.OffscreenWindow()
    window.set_default_size(min(4096, max(64, width)), min(4096, max(64, viewport_height)))
    window.add(view)
    window.show_all()
    loop = GLib.MainLoop()
    state = {"surface": None, "error": None}

    def snap_done(web, result):
        try:
            state["surface"] = web.get_snapshot_finish(result)
        except Exception as exc:
            state["error"] = exc
        loop.quit()

    def loaded(web, event):
        if event == WebKit2.LoadEvent.FINISHED:
            web.get_snapshot(WebKit2.SnapshotRegion.FULL_DOCUMENT,
                             WebKit2.SnapshotOptions.NONE,
                             None, snap_done)

    view.connect("load-changed", loaded)
    prefix = ('<!doctype html><meta charset="utf-8">'
              '<meta http-equiv="Content-Security-Policy" content="' + POLICY + '">')
    view.load_html(prefix + data.decode("utf-8", "replace").replace("\0", ""), None)
    GLib.timeout_add_seconds(20, lambda: (state.__setitem__("error", TimeoutError()), loop.quit(), False)[2])
    loop.run()
    if state["error"] or state["surface"] is None:
        raise state["error"] or RuntimeError("snapshot failed")
    surface = state["surface"]
    w, h, stride = surface.get_width(), surface.get_height(), surface.get_stride()
    if w * h > MAX_PIXELS:
        raise ValueError("document is too tall")
    surface.flush()
    source = memoryview(surface.get_data())
    channels = (2, 1, 0, 3) if sys.byteorder == "little" else (1, 2, 3, 0)
    header(w, h, 0)
    rgba = bytearray(w * 4)
    for y in range(h):
        row = bytes(source[y * stride:y * stride + w * 4])
        for dst, src in enumerate(channels):
            rgba[dst::4] = row[src::4]
        sys.stdout.buffer.write(rgba)
    sys.stdout.buffer.flush()


def main():
    kind, width, height, page = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
    data = sys.stdin.buffer.read((16 << 20) + 1)
    if len(data) > 16 << 20:
        raise ValueError("file too large")
    if not 1 <= width <= 4096 or not 1 <= height <= 4096:
        raise ValueError("invalid viewport")
    if kind == "pdf":
        pdf(data, width, page)
    elif kind == "html":
        html(data, width, height)
    else:
        raise ValueError("invalid kind")


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        sys.stderr.write(type(exc).__name__ + ": " + str(exc) + "\n")
        sys.exit(1)
