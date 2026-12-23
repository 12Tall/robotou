"""Offline screenshot OCR using local Tesseract CLI."""

import functools
import io
import os
import shutil
import subprocess
from PIL import Image

_LANG_ORDER = ("eng", "chi_sim", "chi_tra", "jpn")
_MAX_SIDE = 4096
_MAX_PIXELS = 16_000_000
_NO_WIN = getattr(subprocess, "CREATE_NO_WINDOW", 0) if os.name == "nt" else 0
_RESAMPLE = getattr(Image, "Resampling", Image).LANCZOS


@functools.lru_cache(maxsize=4)
def _available_langs(exe: str) -> str:
    try:
        res = subprocess.run(
            [exe, "--list-langs"], capture_output=True, text=True,
            encoding="utf-8", errors="replace", timeout=5, creationflags=_NO_WIN,
        )
    except (OSError, subprocess.SubprocessError):
        return "eng"
    if res.returncode != 0:
        return "eng"
    avail = {line.strip() for line in res.stdout.splitlines()[1:] if line.strip()}
    chosen = [lang for lang in _LANG_ORDER if lang in avail]
    return "+".join(chosen) if chosen else "eng"


def _prepare_png(image: Image.Image) -> bytes:
    work = image if image.mode == "RGB" else image.convert("RGB")
    w, h = work.size
    if w > _MAX_SIDE or h > _MAX_SIDE or w * h > _MAX_PIXELS:
        scale = min(_MAX_SIDE / max(w, h), (_MAX_PIXELS / (w * h)) ** 0.5)
        work = work.resize((max(1, int(w * scale)), max(1, int(h * scale))), _RESAMPLE)
    buf = io.BytesIO()
    work.save(buf, format="PNG")
    return buf.getvalue()


def recognize(image: Image.Image, zh: bool = False) -> str:
    """Recognize text from a PIL RGB image via local tesseract stdin PNG."""
    if image is None or not hasattr(image, "size") or min(image.size) <= 0:
        raise RuntimeError("图像为空或无效。" if zh else "Image is empty or invalid.")
    exe = shutil.which("tesseract")
    if not exe:
        raise RuntimeError("未在 PATH 中找到 tesseract。" if zh else "tesseract CLI not found on PATH.")
    png_data = _prepare_png(image)
    langs = _available_langs(exe)
    try:
        res = subprocess.run(
            [exe, "stdin", "stdout", "-l", langs],
            input=png_data, capture_output=True, timeout=15, creationflags=_NO_WIN,
        )
    except subprocess.TimeoutExpired as exc:
        raise RuntimeError("OCR 识别超时。" if zh else "OCR recognition timed out.") from exc
    except OSError as exc:
        raise RuntimeError(f"无法启动 tesseract：{exc}" if zh else f"Failed to run tesseract: {exc}") from exc
    if res.returncode != 0:
        msg = res.stderr.decode("utf-8", errors="replace").strip() or f"exit {res.returncode}"
        raise RuntimeError(f"OCR 识别失败：{msg}" if zh else f"OCR failed: {msg}")
    text = res.stdout.decode("utf-8", errors="replace").replace("\r\n", "\n").replace("\r", "\n")
    return "\n".join(line.rstrip() for line in text.splitlines()).strip()
