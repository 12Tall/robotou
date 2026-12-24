"""Check Markdown preview, visual edit, buffer ownership and explicit disk save."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from PIL import Image, ImageGrab
import desktop_tray as x11


def verify(exe, home):
    root = home / "project"
    root.mkdir()
    (home / "config").mkdir()
    (home / "config/config.toml").write_text(
        '[desktop]\ntray=false\ncalendar_wallpaper=false\n')
    path = root / "demo.md"
    original = "![photo](a%20b.png)\n"
    path.write_text(original)
    Image.new("RGB", (180, 120), "#ad2277").save(root / "a b.png")
    env = {k: os.environ[k] for k in ("PATH", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                     "LD_LIBRARY_PATH", "XDG_RUNTIME_DIR") if k in os.environ}
    env.update(HOME=str(home), ROBOTOU_HOME=str(home), XDG_CONFIG_HOME=str(home / "config"),
               WINIT_X11_SCALE_FACTOR="1", ROBOTOU_DISPLAY="gui", SHELL="/bin/bash",
               ROBOTOU_SINGLE_INSTANCE="0", LANG="C.UTF-8")
    screen = x11.screen = x11.display.Display()
    app = subprocess.Popen([exe, "--fresh", str(root)], cwd=root, env=env)

    def frame():
        assert app.poll() is None
        return ImageGrab.grab(xdisplay=env["DISPLAY"])

    def contains(rgb):
        return any(c == rgb and count > 8000 for count, c in frame().getcolors(1 << 20))

    try:
        win = x11.window()
        win.configure(width=1360, height=820)
        screen.sync()
        x11.key("Escape")
        x11.key("a", "Alt_L")
        for char in "file preview_rich demo.md":
            if char == "_":
                x11.key("minus", "Shift_L")
            else:
                x11.key({" ": "space", ".": "period"}.get(char, char))
        x11.key("Return")
        x11.wait_for(lambda: contains((173, 34, 119)), "missing linked preview image")
        x11.key("v")
        editor = x11.wait_for(lambda: next((w for w in x11.windows() if w.id != win.id), None), "no Markdown editor")
        editor.set_input_focus(x11.X.RevertToParent, x11.X.CurrentTime)
        screen.sync()
        time.sleep(1)
        x11.wait_for(lambda: contains((173, 34, 119)), "missing linked editor image")
        x11.key("End", "Control_L")
        x11.key("Return")
        x11.key("q")
        # Tab backwards from the body through the source and file controls.
        for count, name in [(3, "plot.png"), (2, "doc.md")]:
            for _ in range(count):
                x11.key("Tab", "Shift_L")
            x11.key("Return")
            time.sleep(.2)
            for char in name:
                x11.key("period" if char == "." else char)
            x11.key("Return")
            time.sleep(.25)
        x11.key("s", "Control_L")
        time.sleep(.6)
        assert path.read_text() == original
        x11.key("Escape")
        x11.wait_for(lambda: len(x11.windows()) == 1, "editor still open")
        win.set_input_focus(x11.X.RevertToParent, x11.X.CurrentTime)
        screen.sync()
        x11.key("s", "Control_L")
        x11.wait_for(lambda: "q" in path.read_text(), "change not applied")
        saved = path.read_text()
        assert original.strip() in saved and "![plot.png](plot.png)" in saved and "[doc.md](doc.md)" in saved, saved
        print("Markdown linked image, visual editing and explicit save passed")
    finally:
        if len(sys.argv) > 2 and app.poll() is None:
            frame().save(sys.argv[2])
        app.terminate()
        app.wait(timeout=6)
        screen.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        verify(str(Path(sys.argv[1]).resolve()), Path(tmp))
