"""Isolated HTML/PDF rasterizer. Input is one bounded document; output is JSON + RGBA."""
import json
import os
import math
import re
import shutil
import subprocess
import sys
from urllib.parse import unquote

MAX_PIXELS = 16_000_000
POLICY = ("default-src 'none'; script-src 'none'; style-src 'unsafe-inline' data:; img-src data:; "
          "font-src data:; base-uri 'none'; form-action 'none'; connect-src 'none'; "
          "media-src 'none'; object-src 'none'; frame-src 'none'")


links = []
anchors = {}


def header(width, height, pages):
    if width < 1 or height < 1 or width * height > MAX_PIXELS:
        raise ValueError("invalid image")
    info = {"width": width, "height": height, "pages": pages}
    if links:
        info["links"] = links
    if anchors:
        info["anchors"] = anchors
    # Leave room for JSON escapes within the host's bounded header.
    while True:
        payload = (json.dumps(info, ensure_ascii=False) + "\n").encode()
        if len(payload) <= 256 * 1024:
            break
        if anchors:
            anchors.clear()
        else:
            del links[len(links)//2:]
    sys.stdout.buffer.write(payload)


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


def qt_markup(source):
    # Qt flattens MathML (e.g. x² becomes x2). Keep the escaped TeX source.
    source = re.sub(r'<math alttext="([^"<>]*)"[^>]*>.*?</math>',
                    lambda m: "<code>" + m[1] + "</code>", source, flags=re.S)
    # QTextDocument can hide every sibling after an unclosed HTML link tag.
    # Preserve text, comments, quoted attributes and already closed tags verbatim.
    if not re.search(r"<link\b", source, re.I):
        return source
    from html.parser import HTMLParser
    from io import StringIO

    class Links(HTMLParser):
        row = 1
        offset = 0
        start = 0

        def handle_starttag(self, tag, attrs):
            if tag == "link":
                row, col = self.getpos()
                while self.row < row:
                    self.offset = source.index("\n", self.offset) + 1
                    self.row += 1
                end = self.offset + col + len(self.get_starttag_text()) - 1
                output.write(source[self.start:end])
                output.write(" /")
                self.start = end

        def handle_startendtag(self, tag, attrs):
            pass

    output = StringIO()
    parser = Links()
    parser.feed(source)
    parser.close()
    if not parser.start:
        return source
    output.write(source[parser.start:])
    return output.getvalue()


def page_height(width):
    # Keep in sync with RichPane::jump_to. Leave room for layout rounding.
    return min(10000, 15000000 // width)


def rich_text(data, width, page=1):
    # A portable, static HTML subset. Never let the default loader open a URL or path.
    os.environ["QT_QPA_PLATFORM"] = "offscreen"
    from PyQt6.QtGui import QGuiApplication, QTextDocument, QImage, QPainter

    class Document(QTextDocument):
        def loadResource(self, kind, url):
            if url.scheme() == "data":
                import base64
                prefix, _, encoded = bytes(url.toEncoded()).partition(b",")
                try:
                    if prefix.startswith(b"data:image/") and prefix.endswith(b";base64"):
                        return QImage.fromData(base64.b64decode(encoded, validate=True))
                    if prefix == b"data:text/css;base64":
                        return base64.b64decode(encoded, validate=True).decode("utf-8", "replace")
                except ValueError:
                    pass
            return QImage()

    app = QGuiApplication([])
    doc = Document()
    doc.setHtml(qt_markup(data.decode("utf-8", "replace")))
    doc.setTextWidth(width)
    height = max(1, math.ceil(doc.size().height()))
    stride = page_height(width)
    pages = math.ceil(height / stride)
    offset = (max(1, min(page, pages)) - 1) * stride
    height = min(height - offset, stride)
    # QTextDocument gives link fragments in logical document coordinates.
    duplicates = {}
    block = doc.begin()
    while block.isValid() and (len(links) < 256 or len(anchors) < 256):
        box = doc.documentLayout().blockBoundingRect(block)
        if block.blockFormat().headingLevel():
            slug = re.sub(r"\s+", "-", re.sub(r"[^\w\s-]", "", block.text().strip().lower()))
            count = duplicates.get(slug, 0)
            duplicates[slug] = count + 1
            if count:
                slug += "-" + str(count)
            if len(anchors) < 256 and len(slug.encode()) <= 384:
                anchors.setdefault(slug, max(0, int(box.y())))
        it = block.begin()
        while not it.atEnd() and (len(links) < 256 or len(anchors) < 256):
            part = it.fragment()
            attr = part.charFormat()
            for name in attr.anchorNames():
                if len(anchors) < 256 and len(name.encode()) <= 384:
                    anchors.setdefault(name, max(0, int(box.y())))
            href = attr.anchorHref()
            if href and len(links) < 256 and len(href.encode()) <= 384:
                start = part.position() - block.position()
                end = start + part.length()
                layout = block.layout()
                for i in range(layout.lineCount()):
                    line = layout.lineAt(i)
                    lo = max(start, line.textStart())
                    hi = min(end, line.textStart() + line.textLength())
                    if hi <= lo:
                        continue
                    x1, x2 = line.cursorToX(lo)[0], line.cursorToX(hi)[0]
                    y = int(box.y() + line.y()) - offset
                    if y < 0 or y >= height:
                        continue
                    links.append(dict(href=href, x=max(0,int(box.x()+min(x1,x2))),
                                      y=y, w=math.ceil(abs(x2-x1)), h=math.ceil(line.height())))
                    if len(links) >= 256:
                        break
            it += 1
        block = block.next()
    for link in links:
        if link["href"].startswith("#"):
            link["anchor"] = anchors.get(unquote(link["href"][1:]))
    picture = QImage(width, height, QImage.Format.Format_RGBA8888)
    picture.fill(0xffffffff)
    painter = QPainter(picture)
    painter.translate(0, -offset)
    doc.drawContents(painter)
    painter.end()
    bits = picture.constBits()
    bits.setsize(picture.sizeInBytes())
    emit(width, height, pages if pages > 1 else 0, memoryview(bits))


def simple_html(data):
    # Only use the static text subset automatically for small, unstyled markup.
    # A new tag, inline styles or images keep the full browser layout.
    if len(data) > 1024 * 1024:
        return False
    return not re.search(
        br"<(?!/?(?:html|head|body|title|p|br|hr|h[1-6]|b|strong|u|i|em|s|pre|code|"
        br"blockquote|ol|ul|li|div|span|a)\s*/?>|!doctype\s+html\s*>)",
        data, re.IGNORECASE)


def html(data, width, viewport_height, page=1):
    mode = os.environ.get("ROBOTOU_HTML_RENDERER", "auto").lower()
    if mode == "qt":
        return rich_text(data, width, page)
    if sys.platform != "linux" or not (os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY")):
        return rich_text(data, width, page)
    if mode == "auto" and simple_html(data):
        try:
            return rich_text(data, width, page)
        except ImportError:
            pass
    try:
        import gi
        gi.require_foreign("cairo")
        gi.require_version("Gtk", "3.0")
        gi.require_version("WebKit2", "4.1")
        from gi.repository import GLib, Gtk, WebKit2
    except (ImportError, ValueError):
        return rich_text(data, width, page)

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
    window.set_default_size(min(4096, max(64, width)), min(4096, page_height(width), max(64, viewport_height)))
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

    def measured(web, result, _):
        try:
            rects, positions, state["pages"] = json.loads(web.evaluate_javascript_finish(result).to_string())
            anchors.update((name, y) for name, y in positions if len(name.encode()) <= 384)
            links.extend(r for r in rects if len(r["href"].encode()) <= 384)
        except Exception as exc:
            state["error"] = exc
            loop.quit()
            return
        finally:
            settings.set_enable_javascript(False)
        web.get_snapshot(WebKit2.SnapshotRegion.FULL_DOCUMENT,
                         WebKit2.SnapshotOptions.NONE,
                         None, snap_done)

    def loaded(web, event):
        if event == WebKit2.LoadEvent.FINISHED:
            # Only the isolated measurement world runs this fixed script. Keep
            # anchors in document coordinates and link hit boxes page-local.
            script = """(() => {
              const rows = [];
              const stride = STRIDE;
              const total = document.documentElement.scrollHeight;
              const pages = Math.max(1, Math.ceil(total / stride));
              const offset = (Math.min(PAGE_NUMBER, pages) - 1) * stride;
              const duplicates = new Map();
              const headings = new Map();
              for (const node of document.querySelectorAll('[id],a[name]')) {
                const id = node.id || node.getAttribute('name');
                if (id && id.length <= 384 && !headings.has(id)) headings.set(id, node);
                if (headings.size >= 256) break;
              }
              for (const node of document.querySelectorAll('h1,h2,h3,h4,h5,h6')) {
                const slug = node.textContent.trim().toLowerCase().replace(/[^\\p{L}\\p{N}_\\s-]/gu,'').replace(/\\s+/g,'-');
                const count = duplicates.get(slug) || 0;
                duplicates.set(slug, count + 1);
                const id = count ? slug + '-' + count : slug;
                if (!headings.has(id)) headings.set(id, node);
                if (headings.size >= 256) break;
              }
              const positions = [];
              for (const [name, node] of headings) {
                if (name.length <= 384) positions.push([name, Math.max(0, Math.floor(node.getBoundingClientRect().top))]);
                if (positions.length >= 256) break;
              }
              outer: for (const a of document.querySelectorAll('a[href]')) {
                const href = a.getAttribute('href');
                if (!href || href.length > 384) continue;
                let dest = null;
                if (href.startsWith('#')) {
                  let id = href.slice(1);
                  try { id = decodeURIComponent(id); } catch {}
                  dest = document.getElementById(id) || headings.get(id);
                }
                for (const r of a.getClientRects()) {
                  if (r.y < offset || r.y >= offset + stride) continue;
                  rows.push({href, x: Math.max(0,Math.floor(r.x)), y: Math.max(0,Math.floor(r.y - offset)),
                      w: Math.ceil(r.width), h: Math.ceil(r.height),
                      anchor: dest ? Math.max(0,Math.floor(dest.getBoundingClientRect().top)) : null});
                  if (rows.length >= 256) break outer;
                }
              }
              if (pages > 1 || document.documentElement.scrollWidth > innerWidth) {
                const clip = document.createElement("div");
                clip.style.cssText = "margin:0!important;padding:0!important;border:0!important;display:block!important;overflow:hidden!important;position:relative!important;height:" +
                    Math.min(total-offset, stride) + "px!important";
                const body = document.body;
                document.documentElement.appendChild(clip);
                clip.appendChild(body);
                clip.scrollTop = offset;
              }
              return JSON.stringify([rows, positions, pages > 1 ? pages : 0]);
            })()"""
            script = script.replace("STRIDE", str(page_height(width))).replace("PAGE_NUMBER", str(max(1, page)))
            settings.set_enable_javascript(True)
            web.evaluate_javascript(script, -1, "robotou-measure", None, None, measured, None)

    view.connect("load-changed", loaded)
    prefix = ('<!doctype html><meta charset="utf-8">'
              '<meta http-equiv="Content-Security-Policy" content="' + POLICY + '">'
              '<style>:where(img){max-width:100%;height:auto} :where(pre){white-space:pre-wrap;overflow-wrap:anywhere}</style>')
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
    header(w, h, state.get("pages", 0))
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
        html(data, width, height, page)
    else:
        raise ValueError("invalid kind")


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        sys.stderr.write(type(exc).__name__ + ": " + str(exc) + "\n")
        sys.exit(1)
