"""Exercise the planned image → Agent draft flow on an isolated X11 display."""
import os
from pathlib import Path
from shutil import copyfile
import subprocess
import sys
import tempfile
import time

from PIL import Image, ImageGrab
import desktop_tray as x11


def verify(executable, home, output=None):
    project = home / "project"
    project.mkdir()
    # Distinctive flat color lets us measure actual rendered coverage without
    # depending on font antialiasing or the exact position of the preview.
    color = (182, 74, 151)
    Image.new("RGB", (1600, 800), color).save(project / "sample.png")
    copyfile(Path(__file__).resolve().parents[3] / "assets/icon/robotou-512.png",
             project / "workspace.png")
    config = home / "config"
    config.mkdir()
    (config / "config.toml").write_text(
        '[ui]\nlanguage="zh-CN"\n[desktop]\ntray=false\ncalendar_wallpaper=false\n'
        '[agent]\nprovider="local"\n[providers.local]\nkind="openai"\n'
        'base_url="http://127.0.0.1:1/v1"\nmodel="local-review"\napi_key_env=""\n')
    env = {k: os.environ[k] for k in ("PATH", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                     "LD_LIBRARY_PATH", "XDG_RUNTIME_DIR") if k in os.environ}
    env.update(HOME=str(home), ROBOTOU_HOME=str(home), XDG_CONFIG_HOME=str(config),
               WINIT_X11_SCALE_FACTOR="1", ROBOTOU_DISPLAY="gui", SHELL="/bin/bash",
               ROBOTOU_SINGLE_INSTANCE="0", LANG="C.UTF-8")
    screen = x11.screen = x11.display.Display()
    app = subprocess.Popen([executable, "--fresh", str(project)], env=env)

    def frame():
        assert app.poll() is None, "workspace exited"
        return ImageGrab.grab(xdisplay=os.environ["DISPLAY"])

    def pixels():
        return next((n for n, rgb in frame().getcolors(1 << 20) if rgb == color), 0)

    def divider():
        # Find the horizontal rule under the image, ignoring its caption,
        # preview pixels and any text in the log or shell.
        image = frame()
        for y in range(390, 665):
            rgb = image.getpixel((500, y))
            if rgb != color and min(rgb) > 80 and all(
                    image.getpixel((x, y)) == rgb for x in range(400, 800, 20)):
                return y
        return 0

    def removals():
        # Find the red remove buttons on draft lines above the prompt.
        strip = frame().crop((995, 665, 1359, 755))
        return [(995 + i % strip.width, 665 + i // strip.width)
                for i, (r, g, b) in enumerate(strip.getdata())
                if r > 135 and r > g + 50 and r > b + 35]

    def mouse(event, x, y):
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=x, y=y)
        if event:
            x11.xtest.fake_input(screen, event, 1)
        screen.sync()
        time.sleep(.1)

    def drag(row=0):
        # The first file follows the root row directly. Rows are 18 px high.
        mouse(x11.X.ButtonPress, 80, 95 + 18 * row)
        for x in (110, 350, 900, 1200):
            mouse(None, x, 190)
        mouse(x11.X.ButtonRelease, 1200, 190)

    try:
        win = x11.window()
        win.configure(width=1360, height=820)
        screen.sync()
        x11.key("Escape")
        x11.key("a", "Alt_L")
        for char in "file preview_rich sample.png":
            if char == "_":
                x11.key("minus", "Shift_L")
            else:
                x11.key({" ": "space", ".": "period"}.get(char, char))
        x11.key("Return")
        x11.wait_for(lambda: pixels() > 100000, "missing image in workspace")
        fitted = pixels()
        x11.key("1")
        x11.wait_for(lambda: pixels() > fitted, "original-size view did not zoom")
        x11.key("f")
        x11.wait_for(lambda: pixels() == fitted, "fit did not restore image")
        x11.key("0", "Alt_L")
        x11.wait_for(lambda: 50000 < pixels() < fitted, "Agent did not share the workspace")
        shared = pixels()
        assert not removals()
        drag()
        buttons = x11.wait_for(removals, "missing draft attachment")
        drag()
        time.sleep(.4)
        assert removals() == buttons, "duplicate reference"
        win.configure(width=670, height=465)
        screen.sync()
        x11.wait_for(lambda: pixels() < shared, "workspace did not shrink")
        win.configure(width=1360, height=820)
        screen.sync()
        x11.wait_for(lambda: pixels() == shared and removals() == buttons,
                     "preview or draft lost on resize")
        x11.key("9", "Alt_L")
        top = x11.wait_for(divider, "Git did not span the workspace below the image")
        mouse(x11.X.ButtonPress, 550, top)
        mouse(None, 550, top - 90)
        mouse(x11.X.ButtonRelease, 550, top - 90)
        x11.wait_for(lambda: divider() == top - 90, "Git divider did not move")
        # The divider can move before the resized preview finishes rendering.
        x11.wait_for(lambda: 0 < pixels() < shared and removals() == buttons,
                     "resized preview or draft lost after Git drag")
        x11.key("4", "Alt_L")
        x11.wait_for(lambda: divider() > top, "terminal did not use its own height")
        x11.key("4", "Alt_L")
        x11.wait_for(lambda: divider() == top - 90, "Git height lost after terminal toggle")
        assert removals() == buttons
        # Hiding the terminal returns focus to the center. Focus Git again.
        x11.key("9", "Alt_L")
        x11.key("Down", "Control_L", "Alt_L", "Shift_L")
        x11.wait_for(lambda: divider() == top - 54, "Git keyboard resize failed")
        for _ in range(2):
            mouse(x11.X.ButtonPress, 550, top - 54)
            mouse(x11.X.ButtonRelease, 550, top - 54)
        x11.wait_for(lambda: divider() == top, "double-click did not reset Git height")
        x11.key("9", "Alt_L")
        x11.wait_for(lambda: not divider() and pixels() == shared, "Git panel did not hide")
        print("Git divider, draft retention and terminal layout restore passed", flush=True)
        point = buttons[len(buttons) // 2]
        # Close the live image first. A reference must open a real image instead of
        # a metadata document. Reopening the same reference keeps its zoom.
        mouse(x11.X.ButtonPress, 540, 240)
        mouse(x11.X.ButtonRelease, 540, 240)
        x11.key("Escape")
        x11.wait_for(lambda: pixels() == 0, "live preview did not close")

        def preview_reference():
            for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
                mouse(event, point[0] - 50, point[1])

        preview_reference()
        x11.wait_for(lambda: pixels() == shared, "no pixels in Agent image preview")
        x11.key("1")
        x11.wait_for(lambda: pixels() > shared, "draft image zoom failed")
        zoomed = pixels()
        preview_reference()
        time.sleep(.4)
        assert pixels() == zoomed, "reopening a draft image lost zoom"
        x11.key("f")
        x11.wait_for(lambda: pixels() == shared, "draft fit failed")
        mouse(x11.X.ButtonPress, *point)
        mouse(x11.X.ButtonRelease, *point)
        x11.wait_for(lambda: not removals(), "reference removal failed")
        assert pixels() == shared
        # Open another reference while the first tab remains open. Check the
        # orange portion of the project icon inside the viewer, away from text.
        drag(row=1)
        buttons = x11.wait_for(removals, "missing icon reference")
        point = buttons[len(buttons) // 2]
        preview_reference()

        def icon_visible():
            colors = frame().crop((400, 130, 850, 680)).getcolors(1 << 20)
            return sum(n for n, (r, g, b) in colors if r > 210 and 90 < g < 200 and b < 90) > 9000

        x11.wait_for(icon_visible, "draft did not switch to the PNG icon")
        if output:
            output.mkdir(parents=True, exist_ok=True)
            frame().save(output / "draft-image.png")
        print("image fit, original size, drag, deduplication, resize and removal passed", flush=True)
    finally:
        app.terminate()
        app.wait(timeout=5)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        verify(str(Path(sys.argv[1]).resolve()), Path(directory),
               Path(sys.argv[2]) if len(sys.argv) > 2 else None)
