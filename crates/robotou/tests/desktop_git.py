"""Exercise the Git scrollbar at the window resize edge on a private X display."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from PIL import ImageGrab
import desktop_tray as x11


def verify(binary, home, scale, cell):
    project = home / "project"
    project.mkdir()
    config = home / "config"
    config.mkdir()
    (config / "config.toml").write_text(
        '[ui]\nlanguage="en"\n[desktop]\ntray=false\ncalendar_wallpaper=false\n')
    env = {k: os.environ[k] for k in ("PATH", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                     "LD_LIBRARY_PATH", "XDG_RUNTIME_DIR") if k in os.environ}
    env.update(HOME=str(home), ROBOTOU_HOME=str(home), XDG_CONFIG_HOME=str(config),
               ROBOTOU_DISPLAY="gui", ROBOTOU_SINGLE_INSTANCE="0", WINIT_X11_SCALE_FACTOR=str(scale),
               GIT_CONFIG_NOSYSTEM="1", SHELL="/bin/bash", LANG="C.UTF-8")
    subprocess.run(["git", "init", "-q"], cwd=project, env=env, check=True)
    for i in range(500):
        (project / f"change-{i:03}.txt").touch()

    screen = x11.screen = x11.display.Display()
    # No spare pixels between the last cell and the window edge.
    width, height = 1260, 784
    row = cell * 2

    def thumb_top():
        top = height // 3
        strip = ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(width - cell, top, width, height - 2 * row))
        pixels = strip.load()
        rows = [y for y in range(strip.height)
                if all(pixels[x, y] == (206, 218, 234) for x in (0, cell // 2, cell - 1))]
        if len(rows) == row and rows[-1] - rows[0] == row - 1:
            return top + rows[0]
        return None

    def move(x, y, button=None):
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=x, y=y)
        if button is not None:
            x11.xtest.fake_input(screen, button, 1)
        screen.sync()

    app = subprocess.Popen([binary, "--fresh", str(project)], env=env, cwd=project)
    try:
        window = x11.window()
        window.configure(x=0, y=0, width=width, height=height)
        screen.sync()
        x11.key("Escape")
        x11.key("9", "Alt_L")
        x11.key("Right", "Alt_L")
        start = x11.wait_for(thumb_top, "no Git Changes scrollbar at the right edge")
        move(width - 1, start + 8, x11.X.ButtonPress)
        for delta in (3, 8, 45, 16, 0):
            move(width - 48, start + 8 + delta)
            x11.wait_for(lambda: thumb_top() == start + delta, f"drag lost at {delta}px")
            if delta == 8 and scale == 1:
                time.sleep(5.3)  # Hold across the Git panel's five-second refresh.
        move(width - 48, start + 8, x11.X.ButtonRelease)
        move(width - 1, start + 58)
        time.sleep(.25)
        assert thumb_top() == start, "the released thumb followed the pointer"
        print(f"Git edge drag and release passed at {scale}x", flush=True)
    finally:
        if app.poll() is None:
            app.terminate()
            app.wait(timeout=8)
        screen.close()


if __name__ == "__main__":
    for factor, cell_width in [(1, 9), (1.5, 14)]:
        with tempfile.TemporaryDirectory() as folder:
            verify(str(Path(sys.argv[1]).resolve()), Path(folder), factor, cell_width)
