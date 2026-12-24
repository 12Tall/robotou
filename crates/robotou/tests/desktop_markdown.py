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
    Image.new("RGB", (165, 95), "#33bb77").save(root / "plot.png")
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
        def docked():
            for socket in win.query_tree().children:
                try:
                    if socket.get_geometry().width>350 and socket.query_tree().children:
                        return socket
                except (x11.error.BadWindow, x11.error.BadDrawable):
                    continue
        socket=x11.wait_for(docked, "no embedded Markdown editor")
        assert len(x11.windows())==1
        win.configure(width=1150,height=760)
        screen.sync()
        x11.wait_for(lambda: socket.get_geometry().width < 1000, "editor did not resize")
        time.sleep(1)
        x11.wait_for(lambda: contains((173, 34, 119)), "missing linked editor image")
        x11.key("End", "Control_L")
        x11.key("Return")
        x11.key("q")
        # Tab backwards from the body through the source and file controls.
        for count, name in [(3, "plot"), (2, "doc.md")]:
            for _ in range(count):
                x11.key("Tab", "Shift_L")
            x11.key("Return")
            time.sleep(.2)
            if count == 3:
                x11.key("Tab")
                x11.key("Return")
                time.sleep(.5)
            for char in name:
                x11.key("period" if char == "." else char)
            if count == 3:
                x11.key("Down")
                x11.key("Return")
                time.sleep(.2)
            x11.key("Return")
            time.sleep(.25)
            if count == 3:
                x11.wait_for(lambda: contains((51, 187, 119)), "inserted image did not render immediately")
        assert path.read_text() == original
        # Esc must offer to keep a dirty draft. The default keeps editing.
        x11.key("Escape")
        time.sleep(.2)
        x11.key("Return")
        assert docked() and path.read_text() == original
        time.sleep(.4)
        x11.key("t", "Alt_L")
        x11.wait_for(lambda: socket.get_attributes().map_state == x11.X.IsUnmapped,
                     "inactive tab still covered by editor")
        x11.key("Left", "Alt_L")
        x11.wait_for(lambda: contains((51,187,119)), "return lost the draft")
        x11.key("s", "Control_L")
        x11.wait_for(lambda: "q" in path.read_text(), "visual editor did not save directly")
        x11.key("Escape")
        x11.wait_for(lambda: not docked(), "editor still open")
        win.set_input_focus(x11.X.RevertToParent, x11.X.CurrentTime)
        screen.sync()

        saved = path.read_text()
        assert original.strip() in saved and "![plot.png](plot.png)" in saved and "[doc.md](doc.md)" in saved, saved
        rounds = int(os.environ.get("ROBOTOU_MD_STRESS", "0"))
        proc = Path(f"/proc/{app.pid}")
        def sample():
            data = (proc / "status").read_text().splitlines()
            rss = int(next(line for line in data if line.startswith("VmRSS:")).split()[1])
            return rss, len(list((proc / "fd").iterdir())), len(list((proc / "task").iterdir()))

        def editors():
            for task in (proc / "task").glob("*/children"):
                try:
                    for pid in task.read_text().split():
                        if b"__memo_v1" in Path(f"/proc/{pid}/cmdline").read_bytes():
                            return True
                except (FileNotFoundError, ProcessLookupError):
                    continue
            return False

        samples = []
        for turn in range(rounds):
            win.set_input_focus(x11.X.RevertToParent, x11.X.CurrentTime)
            screen.sync()
            x11.key("a","Alt_L")
            for char in "file edit_markdown demo.md":
                if char == "_":
                    x11.key("minus","Shift_L")
                else:
                    x11.key({" ":"space", ".":"period"}.get(char,char))
            x11.key("Return")
            x11.wait_for(docked,"editor missing on reopen")
            x11.wait_for(lambda: contains((173,34,119)), "editor image missing on reopen")
            x11.key("Escape")
            x11.wait_for(lambda: not docked() and not editors(), "editor process did not exit")
            time.sleep(.15)
            samples.append(sample())
            print("cycle", turn+1, "RSS KiB, FDs, threads", samples[-1], flush=True)
        if rounds >= 10:
            base = samples[4]
            assert all(a <= b+limit for a,b,limit in zip(samples[-1],base,(32768,4,4))), samples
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
