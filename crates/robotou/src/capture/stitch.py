"""Manual-scroll long-screenshot stitching (stdlib + Pillow only, no numpy).

stitch(previous, current) finds how far `current` scrolled down relative to
`previous` and returns the newly revealed bottom strip of `current`.
"""
from collections import Counter

from PIL import Image, ImageChops

PIX_TOL = 12      # per-channel difference treated as noise
ROW_TOL = 8       # max row mismatch level (0..255, ~3% of pixels differing)
MIN_ROWS = 4      # min informative rows needed to judge an alignment
ACCEPT = 0.7      # min agreeing share of informative rows (cursor/animation slack)
MARGIN = 0.2      # runner-up alignment must trail the best by this much
MAX_CANDS = 8     # candidate offsets to verify
MAX_SCROLL = 0.8  # max scroll as a fraction of frame height


def _row_hashes(img):
    """Hash every raw RGB row of img."""
    data, stride = img.tobytes(), img.width * 3
    return [hash(data[i:i + stride]) for i in range(0, len(data), stride)]


def _unique(rows, start=0):
    """Map hash -> index for rows at index >= start that occur exactly once."""
    count = Counter(rows)
    return {r: i for i, r in enumerate(rows) if i >= start and count[r] == 1}


def _row_diff(a, b):
    """Per-row mismatch level (0..255): share of pixels differing beyond PIX_TOL."""
    bands = ImageChops.difference(a, b).split()
    worst = bands[0]
    for band in bands[1:]:
        worst = ImageChops.lighter(worst, band)
    mask = worst.point(lambda v: 255 if v > PIX_TOL else 0)
    return list(mask.resize((1, a.height), Image.BOX).getdata())


def _header(levels):
    """Fixed header height: longest top prefix whose rows (>=95%) are unchanged."""
    height = agree = 0
    for y, level in enumerate(levels):
        if level <= ROW_TOL:
            agree += 1
            if agree >= 0.95 * (y + 1):
                height = y + 1
    return height


def _score(prev, cur, d, top, info):
    """(agreeing share, count) of informative rows when current is shifted up by d."""
    w, h = cur.size
    ys = [y for y in range(top, h - d) if y in info]
    if len(ys) < MIN_ROWS:
        return 0.0, len(ys)
    levels = _row_diff(cur.crop((0, top, w, h - d)), prev.crop((0, top + d, w, h)))
    return sum(levels[y - top] <= ROW_TOL for y in ys) / len(ys), len(ys)


def _votes(prev_rows, cur_uniq, top, max_d):
    """Vote scroll offsets from rows unique in both frames (cursor rows just abstain)."""
    prev_uniq = _unique(prev_rows, top)
    votes = Counter()
    for r, y in cur_uniq.items():
        j = prev_uniq.get(r)
        if j is not None and y >= top and 0 < j - y <= max_d:
            votes[j - y] += 1
    return votes


def stitch(previous, current):
    """Return (strip of current to append, its height), or (None, 0) on duplicate.

    Raises ValueError when no single scroll offset is confidently supported.
    """
    if previous.size != current.size:
        raise ValueError("frame sizes differ")
    prev, cur = previous.convert("RGB"), current.convert("RGB")
    w, h = cur.size
    if ImageChops.difference(prev, cur).getbbox() is None:
        return None, 0
    top = _header(_row_diff(prev, cur))
    cur_uniq = _unique(_row_hashes(cur))
    info = set(cur_uniq.values())  # rows unique in current: blank/repeated rows can't vouch

    # "Still": content below the header is (nearly) unchanged, i.e. no scroll.
    s0, n0 = _score(prev, cur, 0, top, info)
    still = top >= h - MIN_ROWS or (n0 >= MIN_ROWS and s0 >= ACCEPT)

    max_d = min(int(h * MAX_SCROLL), h - top - MIN_ROWS)
    votes = _votes(_row_hashes(prev), cur_uniq, top, max_d)
    scored = sorted(
        ((_score(prev, cur, d, top, info)[0], v, d) for d, v in votes.most_common(MAX_CANDS)),
        reverse=True,
    )
    best = scored[0] if scored else (0.0, 0, 0)
    moved = best[0] >= ACCEPT and best[1] >= 2

    if moved and still:
        raise ValueError("ambiguous: frames match both unshifted and shifted")
    if not moved:
        if still:
            return None, 0
        raise ValueError("no confident overlap found")
    if len(scored) > 1 and scored[1][0] >= best[0] - MARGIN:
        raise ValueError("ambiguous overlap: several scroll offsets fit")
    d = best[2]
    # Current row y (below header) equals previous row y + d, so the last d rows are new.
    return cur.crop((0, h - d, w, h)), d
