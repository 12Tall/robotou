"""Isolated Linux GUI smoke test. Requires Xvfb, FFmpeg, libmpv2 and desktop_tray's X11 test dependencies."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from PIL import ImageGrab
import desktop_tray as x11


def verify(exe, home):
    root = home / "project"
    root.mkdir()
    (home / "config").mkdir()
    (home / "config/config.toml").write_text('[desktop]\ntray=false\ncalendar_wallpaper=false\n')
    # Two solid colours make actual decoded frames identifiable, independent of theme or font.
    subprocess.run(["ffmpeg", "-loglevel", "error", "-f", "lavfi", "-i",
                    "color=red:s=320x180:r=15:d=1.5", "-f", "lavfi", "-i",
                    "color=blue:s=320x180:r=15:d=4",
                    "-filter_complex", "concat=n=2:v=1:a=0", "-an", "-c:v", "libx264",
                    str(root / "demo.mp4")], check=True)
    env = {k: os.environ[k] for k in ("PATH", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                      "LD_LIBRARY_PATH", "XDG_RUNTIME_DIR") if k in os.environ}
    env.update(HOME=str(home), ROBOTOU_HOME=str(home), XDG_CONFIG_HOME=str(home / "config"),
               WINIT_X11_SCALE_FACTOR="1", ROBOTOU_DISPLAY="gui", SHELL="/bin/bash",
               ROBOTOU_SINGLE_INSTANCE="0", LANG="C.UTF-8")
    screen = x11.screen = x11.display.Display()
    app = subprocess.Popen([exe, "--fresh", str(root)], cwd=root, env=env)

    def contains(index):
        assert app.poll() is None
        pixels = ImageGrab.grab(xdisplay=env["DISPLAY"]).resize((100, 70))
        return sum(1 for rgb in pixels.getdata() if rgb[index] > 210 and rgb[1] < 40
                   and rgb[2-index] < 40) > 200

    try:
        win = x11.window()
        win.configure(width=1200, height=760)
        screen.sync()
        x11.key("Escape")
        x11.key("a", "Alt_L")
        for char in "file preview demo.mp4":
            x11.key({" ": "space", ".": "period"}.get(char, char))
        x11.key("Return")
        x11.wait_for(lambda: contains(0), "missing paused video")
        time.sleep(1.8)
        assert contains(0), "unexpected autoplay"
        x11.key("f")
        time.sleep(.4)
        x11.key("Escape")
        time.sleep(.4)
        assert contains(0), "first Escape should exit full screen without closing the tab"
        x11.key("space")
        x11.wait_for(lambda: contains(2), "Space did not advance video")
        x11.key("space")
        x11.key("Left")
        x11.wait_for(lambda: contains(0), "Left did not seek back")
        x11.key("Escape")
        x11.wait_for(lambda: not contains(0), "Escape did not close the player")
        print("MP4 first frame, play, pause, seek and close passed")
    finally:
        if len(sys.argv) > 2 and app.poll() is None:
            ImageGrab.grab(xdisplay=env["DISPLAY"]).save(sys.argv[2])
        app.terminate()
        app.wait(timeout=6)
        screen.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        verify(str(Path(sys.argv[1]).resolve()), Path(tmp))
