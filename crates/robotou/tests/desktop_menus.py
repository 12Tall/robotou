"""Compare the seven menu frames opened by mouse, mnemonic and arrow keys on X11."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

import desktop_tray as x11


def verify(executable, home, scale, columns, rows):
    config = home / "config"
    config.mkdir()
    project = home / "sample"
    project.mkdir()
    (config / "config.toml").write_text(
        '[ui]\nlanguage="en"\n[desktop]\ntray=false\ncalendar_wallpaper=false\n')
    env = dict(os.environ, HOME=str(home), ROBOTOU_HOME=str(home), XDG_CONFIG_HOME=str(config),
               WINIT_X11_SCALE_FACTOR=str(scale), ROBOTOU_DISPLAY="gui", SHELL="/bin/bash")
    for name in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "ROBOTOU_SERVER_DIR"):
        env.pop(name, None)
    cw = int(9 * scale + .5)
    ch = 2 * cw
    w, h = columns * cw, rows * ch
    app = subprocess.Popen([executable, "--fresh", str(project)], env=env)
    try:
        win = x11.window()
        win.configure(width=w, height=h)
        x11.screen.sync()
        time.sleep(.5)
        x11.key("Escape")

        def pixels():
            # Skip status, hints and the title row, which have live indicators.
            return win.get_image(0, ch, w, h - 4 * ch, x11.X.ZPixmap, 0xffffffff).data

        def click(column):
            x11.xtest.fake_input(x11.screen, x11.X.MotionNotify, x=column * cw + cw // 2, y=ch // 2)
            for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
                x11.xtest.fake_input(x11.screen, event, 1)
            x11.screen.sync()

        default = pixels()
        frames = []
        for key in "feivguh":
            x11.key(key, "Alt_L")
            x11.wait_for(lambda: pixels() != default, "menu did not open: " + key)
            frames.append(pixels())
            x11.key("Escape")
            x11.wait_for(lambda: pixels() == default, "menu did not close: " + key)
        assert len(set(frames)) == 7
        if columns >= 90:
            for col, expected in zip((2, 7, 13, 21, 26, 29, 34), frames):
                click(col)
                x11.wait_for(lambda: pixels() == expected, f"wrong menu at column {col}")
            x11.key("Escape")
        click(1)
        for i, expected in enumerate(frames):
            if i:
                x11.key("Right")
            x11.wait_for(lambda: pixels() == expected, f"menu order differs at {i}")
        x11.key("Right")
        x11.wait_for(lambda: pixels() == frames[0], "menu did not wrap to File")
        x11.key("Escape")
        x11.wait_for(lambda: pixels() == default, "workspace changed after menu traversal")
        print(f"{columns}x{rows} scale {scale}: seven menus and cancellation passed", flush=True)
    finally:
        app.terminate()
        app.wait(timeout=5)


if __name__ == "__main__":
    x11.screen = x11.display.Display()
    for settings in [(1, 136, 42), (1.5, 80, 24)]:
        with tempfile.TemporaryDirectory() as directory:
            verify(str(Path(sys.argv[1]).resolve()), Path(directory), *settings)
