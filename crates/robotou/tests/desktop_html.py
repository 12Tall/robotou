"""Check actual editor input routing with XTest and a disposable offline HTML file."""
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
    (home / "config/config.toml").write_text(
        '[desktop]\ntray=false\ncalendar_wallpaper=false\n')
    (root / "demo.html").write_text("""<style>
        body{margin:0;height:2500px;background:#4577ab}
        button,input{display:block;width:220px;height:80px}
        button{background:#ad2277}
        </style>
        <button onclick="document.body.style.background='#33bb77'">Go</button>
        <input oninput="window.typed=true;if(this.value==='eij')document.body.style.background='#db9944'">
        <script>onscroll=()=>document.body.style.background=
            document.querySelector('input').value==='eij' && !window.typed?'#8844aa':'#aa7788'</script>""")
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

    def click(x, y, button=1):
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=x, y=y)
        for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
            x11.xtest.fake_input(screen, event, button)
            screen.sync()
            time.sleep(.14)

    try:
        win = x11.window()
        win.configure(width=1360, height=820)
        screen.sync()
        x11.key("Escape")
        x11.key("a", "Alt_L")
        for char in "file preview_rich demo.html":
            if char == "_":
                x11.key("minus", "Shift_L")
            else:
                x11.key({" ": "space", ".": "period"}.get(char, char))
        x11.key("Return")
        x11.wait_for(lambda: contains((173, 34, 119)), "missing HTML button")
        image = frame()
        i = next(i for i, rgb in enumerate(image.getdata()) if rgb == (173, 34, 119))
        x, y = i % image.width + 70, i // image.width + 34
        click(x, y)
        x11.wait_for(lambda: contains((51, 187, 119)), "button failed")
        click(x, y + 82)
        for char in "eij":
            x11.key(char)
        x11.wait_for(lambda: contains((219, 153, 68)), "preview shortcuts consumed input")
        click(x + 180, y, 5)
        x11.wait_for(lambda: contains((170, 119, 136)), "wheel failed")
        win.configure(width=940, height=760)
        screen.sync()
        x11.wait_for(lambda: contains((136, 68, 170)), "resize lost scroll or typed text")
        x11.key("t", "Alt_L")
        x11.wait_for(lambda: not contains((136, 68, 170)), "new tab did not hide preview")
        x11.key("Left", "Alt_L")
        x11.wait_for(lambda: contains((136, 68, 170)), "tab switch lost scroll or typed text")
        x11.key("Escape")
        x11.key("j")
        x11.wait_for(lambda: contains((69, 119, 171)), "script toggle did not reset page")
        click(x, y)
        time.sleep(.4)
        assert not contains((51, 187, 119)), "script ran in static preview"
        print("Live HTML button, text input, wheel, resize, tab switch, Esc and static mode passed")
    finally:
        if len(sys.argv) > 2 and app.poll() is None:
            frame().save(sys.argv[2])
        app.terminate()
        app.wait(timeout=6)
        screen.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        verify(str(Path(sys.argv[1]).resolve()), Path(tmp))
