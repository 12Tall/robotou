#!/usr/bin/env python3
"""Builds robotou's icon files from the source art, robotou.png (256x256 pixel art).

  python3 -I assets/icon/make_icon.py   (needs Pillow)
writes robotou-<size>.png and robotou.ico next to this script, and the copy of
robotou.ico that robotou embeds (crates/robotou-core/assets/robotou.ico, shared by
the binary's Windows resource and the File and Mail web pages).
"""
import shutil
import os

from PIL import Image

HERE = os.path.dirname(os.path.abspath(__file__))


def scaled(src, size):
    if size >= src.width:
        # Pixel art: enlarge by whole pixels only.
        return src.resize((size, size), Image.NEAREST)
    return src.resize((size, size), Image.LANCZOS)


def main():
    src = Image.open(os.path.join(HERE, "robotou.png")).convert("RGBA")
    sizes = [16, 24, 32, 48, 64, 128, 256]
    images = {n: scaled(src, n) for n in sizes + [512]}
    for n in (16, 32, 48, 128, 256, 512):
        images[n].save(os.path.join(HERE, f"robotou-{n}.png"), optimize=True)
    images[256].save(os.path.join(HERE, "robotou.ico"), sizes=[(n, n) for n in sizes],
                     append_images=[images[n] for n in sizes[:-1]])
    embedded = os.path.join(HERE, "..", "..", "crates", "robotou-core", "assets", "robotou.ico")
    os.makedirs(os.path.dirname(embedded), exist_ok=True)
    shutil.copyfile(os.path.join(HERE, "robotou.ico"), embedded)


if __name__ == "__main__":
    main()
