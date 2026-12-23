"""Renderer routing and wire format tests. Run with python3 -B preview_renderer.py."""
import importlib.util
import io
import json
from pathlib import Path
import unittest
from unittest.mock import patch

source = Path(__file__).resolve().parents[1] / "src/preview/rich.py"
spec = importlib.util.spec_from_file_location("rich_preview", source)
preview = importlib.util.module_from_spec(spec)
spec.loader.exec_module(preview)


class PreviewRenderer(unittest.TestCase):
    def test_qt_stylesheet_does_not_hide_following_links_and_images(self):
        before = '<!-- <link> -->\n<link href="a.css" />\n'
        after = '<p><a href="other.html">Open</a></p><img src="sample.png">'
        style = '<LINK rel="stylesheet"\n title="a>b" href="style.css">'
        self.assertEqual(preview.qt_markup(before + style + after),
                         before + style[:-1] + " />" + after)

    def test_auto_only_uses_static_text_for_simple_markup(self):
        self.assertTrue(preview.simple_html(b"<!doctype html><P>hello<br />world</P>"))
        for markup in (b"<style>p{color:red}</style>", b"<p STYLE='color:red'>",
                       b"<img src='data:...'>", b"<table>", b"<svg/>", b"<pre class=x>",
                       b"x" * (1024 * 1024 + 1)):
            self.assertFalse(preview.simple_html(markup))

    @patch.dict(preview.os.environ, DISPLAY=":1", ROBOTOU_HTML_RENDERER="auto")
    @patch.object(preview.sys, "platform", "linux")
    def test_auto_can_render_without_importing_the_browser(self):
        with patch.object(preview, "rich_text") as render:
            preview.html(b"<p>hello</p>", 640, 480)
            render.assert_called_once_with(b"<p>hello</p>", 640)

    @patch.dict(preview.os.environ, ROBOTOU_HTML_RENDERER="qt")
    def test_static_mode_skips_the_browser_even_for_tables(self):
        with patch.object(preview, "rich_text") as render:
            preview.html(b"<table/>", 640, 480)
            render.assert_called_once_with(b"<table/>", 640)

    @patch.object(preview.sys, "platform", "linux")
    @patch.object(preview.shutil, "which", side_effect=lambda name: name)
    @patch.object(preview.subprocess, "run")
    def test_pdf_strips_keep_exact_pixel_order_and_alpha(self, run, _which):
        width, height = 257, 256
        rgb = bytes(range(256)) * (width * 3)
        run.side_effect = [
            preview.subprocess.CompletedProcess([], 0, b"Pages: 2\n"),
            preview.subprocess.CompletedProcess([], 0, b"P6\n257 256\n255\n" + rgb),
        ]
        output = io.BytesIO()
        with patch.object(preview.sys, "stdout") as stdout:
            stdout.buffer = output
            preview.pdf(b"sample", width, 2)
        header, rgba = output.getvalue().split(b"\n", 1)
        self.assertEqual(json.loads(header), dict(width=width, height=height, pages=2))
        for channel in range(3):
            self.assertEqual(rgba[channel::4], rgb[channel::3])
        self.assertEqual(rgba[3::4], b"\xff" * (width * height))


if __name__ == "__main__":
    unittest.main()
