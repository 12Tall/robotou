"""Run with python3 -B under Xvfb. No real desktop or network required."""
from pathlib import Path
import unittest
from unittest.mock import patch
import os
import sys
import time

from PIL import Image, ImageDraw, ImageFont

source = Path(__file__).resolve().parents[1] / "src/capture"
tools = {"__name__": "capture"}
for module in ("stitch", "ocr", "overlay"):
    exec(compile((source/f"{module}.py").read_text(), module, "exec"), tools)


def document():
    image = Image.new("RGB", (520, 1400), "white")
    draw = ImageDraw.Draw(image)
    font = ImageFont.truetype("DejaVuSans.ttf", 26)
    for i in range(30):
        draw.text((20, i*46+4), f"Robotou Test {i*19019 + 12345}", fill="#17202c", font=font)
    return image


class CaptureTests(unittest.TestCase):
    @unittest.skipUnless(sys.platform == "linux", "Wayland backend selection")
    @patch.dict(os.environ, WAYLAND_DISPLAY="test", XDG_CURRENT_DESKTOP="KDE")
    def test_wayland_backend(self):
        def capture(args, **options):
            self.assertEqual(args[:-1], ["spectacle", "-b", "-n", "-f", "-o"])
            Image.new("RGB", (72, 64)).save(args[-1])

        with patch("shutil.which", return_value=None), self.assertRaisesRegex(RuntimeError, "backend"):
            tools["grab"]()
        with patch("shutil.which", return_value="tool"), patch("subprocess.run", capture):
            self.assertEqual(tools["grab"]().size, (72, 64))

    def test_otp_capture_and_saved_image_use_private_channel(self):
        import io
        import struct
        import tempfile
        root = tools["tk"].Tk()
        root.withdraw()
        page = document().crop((0, 0, 200, 160))
        expected = b"Q" + struct.pack(">II", 200, 160) + page.convert("RGBA").tobytes()
        overlay = tools["Overlay"](root, page)
        overlay.image = page
        overlay.mode = "review"
        with patch("sys.stdout") as output:
            output.buffer = io.BytesIO()
            overlay.copy(b"Q")
            self.assertEqual(output.buffer.getvalue(), expected)
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "screenshot sample.png"
            page.save(path)
            with patch.object(tools["filedialog"], "askopenfilename", return_value=str(path)), patch.object(sys, "argv", ["capture","en","file"]), patch("sys.stdout") as output:
                output.buffer = io.BytesIO()
                tools["main"]()
                self.assertEqual(output.buffer.getvalue(), expected)

    def test_scroll(self):
        page = document()
        previous = page.crop((0, 0, 520, 500))
        for delta in (1, 70, 220, 395):
            current = page.crop((0, delta, 520, 500+delta))
            strip, count = tools["stitch"](previous, current)
            self.assertEqual(count, delta)
            self.assertEqual(strip.tobytes(), page.crop((0, 500, 520, 500+delta)).tobytes())
        self.assertEqual(tools["stitch"](previous, previous), (None, 0))
        with self.assertRaises(ValueError):
            tools["stitch"](previous, page.crop((0, 750, 520, 1250)))

    def test_ocr(self):
        result = tools["recognize"](document().crop((0, 0, 520, 120)))
        self.assertIn("12345", result)
        with patch("shutil.which", return_value=None), self.assertRaises(RuntimeError):
            tools["recognize"](document(), True)

    def test_scroll_overlay(self):
        self.addCleanup(tools.__setitem__, "grab", tools["grab"])
        root = tools["tk"].Tk()
        root.withdraw()
        self.addCleanup(root.destroy)
        page = document()
        def frame(offset):
            img = Image.new("RGB", (root.winfo_screenwidth(), root.winfo_screenheight()))
            img.paste(page.crop((0, offset, 520, offset+500)), (50, 140))
            return img
        overlay = tools["Overlay"](root, frame(0))
        root.update()
        overlay.draw((50, 140), (570, 640))
        overlay.use_box()
        overlay.scroll()
        for offset in (140, 140, 290):
            tools["grab"] = lambda: frame(offset)
            root.after_cancel(overlay.timer)
            overlay.poll()
        # Done immediately after scrolling must include the frame before the next timer tick.
        tools["grab"] = lambda: frame(360)
        overlay.finish(True)
        self.assertEqual(overlay.image.size, (520, 860))
        self.assertEqual(overlay.image.tobytes(), page.crop((0, 0, 520, 860)).tobytes())
        overlay.ocr()
        root.update()
        self.assertEqual(overlay.mode, "ocr")
        dialog = root.grab_current()
        text = next(w for w in dialog.winfo_children() if isinstance(w, tools["tk"].Text))
        until = time.monotonic() + 20
        while text["state"] == "disabled" and time.monotonic() < until:
            root.update()
            time.sleep(.05)
        self.assertIn("12345", text.get("1.0", "end"))
        dialog.event_generate("<Escape>")
        root.update()
        self.assertEqual(overlay.mode, "review")


if __name__ == "__main__":
    unittest.main()
