"""Check an actual layer-shell calendar in a private, headless Sway session."""
from contextlib import contextmanager
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from PIL import Image


def wait_for(check, message):
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(.2)
    raise AssertionError(message)


@contextmanager
def headless_sway(home, rules):
    env = dict(os.environ, XDG_RUNTIME_DIR=str(home), HOME=str(home),
               ROBOTOU_HOME=str(home), WLR_BACKENDS="headless",
               WLR_RENDERER="pixman", WLR_LIBINPUT_NO_DEVICES="1", SHELL="/bin/bash")
    for name in ("ROBOTOU_DISPLAY", "DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK",
                 "XDG_CONFIG_HOME", "XDG_DATA_HOME", "ROBOTOU_SINGLE_INSTANCE"):
        env.pop(name, None)
    config = home / "sway.conf"
    config.write_text("output HEADLESS-1 resolution 1360x820 scale 2\n"
                      "xwayland disable\ndefault_border none\n"
                      + rules)
    sample = home / "sample"
    sample.mkdir()
    sway = subprocess.Popen(["sway", "-c", str(config)], env=env)
    try:
        def socket(pattern):
            return wait_for(lambda: next((p for p in home.glob(pattern) if p.is_socket()), None),
                            f"Sway did not create {pattern}")

        env["SWAYSOCK"] = str(socket("sway-ipc*"))
        env["WAYLAND_DISPLAY"] = socket("wayland-*").name

        yield env, sample
    finally:
        sway.terminate()
        sway.wait(timeout=5)


def verify(executable, home):
    with headless_sway(home, 'for_window [title="robotou.*"] move scratchpad\n') as (env, sample):
        def frame_matches():
            assert app.poll() is None, "workspace exited"
            data = subprocess.check_output(["grim", "-s", "1", "-"], env=env, timeout=4)
            frame = Image.open(io.BytesIO(data)).convert("RGB")
            if frame.size != output:
                return False
            # The teal rule starts one pixel inside the calendar's upper-left
            # corner. Allow antialiasing from fractional compositor scaling.
            x, y = corner
            accent = frame.crop((x + 2, y, x + 50, y + 4))
            return sum(g > 178 and r < 145 and b > 140 for r, g, b in accent.getdata()) > 25

        app = subprocess.Popen([executable, "--fresh", str(sample)], env=env)
        try:
            sizes = [(2, (680, 410), (374, 12)), (1.25, (1088, 656), (742, 206)),
                     (1, (1360, 820), (1014, 370))]
            # Rapid reversals exercise coalesced configure and scale events.
            for scale, output, corner in (sizes + sizes[-2::-1]) * 3:
                subprocess.run(["swaymsg", "-q", "output", "HEADLESS-1", "scale", str(scale)],
                               env=env, check=True, timeout=4)
                wait_for(frame_matches, f"calendar did not fit at scale {scale}")
                print("scale", scale, "calendar corner", corner, flush=True)
        finally:
            app.terminate()
            app.wait(timeout=5)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temporary:
        verify(str(Path(sys.argv[1]).resolve()), Path(temporary))
