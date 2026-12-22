"""Exercise just the OTP onboarding surfaces on a private X display with a disposable empty vault."""
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
import time

from PIL import ImageGrab
import desktop_tray as x11


def verify(exe, home, output):
    project = home / "northstar"
    project.mkdir()
    config = home / "config"
    config.mkdir()
    (config / "config.toml").write_text(
        '[ui]\nlanguage="zh-CN"\n[desktop]\ntray=false\ncalendar_wallpaper=false\n'
        '[vault]\nremember=false\n')
    env = {k: os.environ[k] for k in ("PATH", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                     "LD_LIBRARY_PATH", "XDG_RUNTIME_DIR") if k in os.environ}
    env.update(HOME=str(home), XDG_CONFIG_HOME=str(config), ROBOTOU_HOME=str(home),
               ROBOTOU_DISPLAY="gui", ROBOTOU_SINGLE_INSTANCE="0", LANG="C.UTF-8",
               SHELL="/bin/bash", WINIT_X11_SCALE_FACTOR="1")
    screen = x11.screen = x11.display.Display()
    app = subprocess.Popen([exe, "--fresh", str(project)], cwd=project, env=env)

    def frame():
        g = window.get_geometry()
        return ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(0, 0, g.width, g.height))

    def snapshot(name):
        time.sleep(.3)
        assert app.poll() is None
        image = frame()
        if output:
            image.save(output / (name + ".png"))
        return image

    def resize(width, height):
        window.configure(width=width, height=height)
        screen.sync()
        time.sleep(.2)

    def primary(image):
        # First filled accent row inside the modal, excluding its border and title bar.
        w, h = image.size
        pixels = image.load()
        for y in range(h // 5, h * 4 // 5):
            run = 0
            for x in range(w // 10, w * 9 // 10):
                run = run + 1 if pixels[x, y] == (114, 204, 220) else 0
                if run == 45 and pixels[x - 1, y + 1] == (114, 204, 220):
                    return x - 22, y + 7
        return None

    def click(point):
        x, y = point
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=x, y=y)
        for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
            x11.xtest.fake_input(screen, event, 1)
        screen.sync()
        time.sleep(.1)

    def error_visible(image):
        w, h = image.size
        colors = image.crop((w // 10, h // 5, w * 9 // 10, h * 4 // 5)).getcolors(1 << 20)
        return sum(n for n, (r, g, b) in colors if r > 220 and g < 150 and b < 155) > 15

    def type_text(text):
        for char in text:
            x11.key(char)

    def vault_created():
        return any(home.glob("**/otp/codes.json"))

    try:
        window = x11.window()
        resize(1080, 684)
        x11.key("Escape")
        x11.key("a", "Alt_L")
        type_text("otp")
        x11.key("Return")
        snapshot("create")
        resize(612, 432)
        start = snapshot("compact")
        click(primary(start))
        assert error_visible(snapshot("short")), "missing validation error"
        test_input = secrets.token_hex(5)
        type_text(test_input)
        click(primary(start))
        confirm = snapshot("confirm")
        assert not error_visible(confirm), "stale validation error"
        x11.key("Return")
        repeat = snapshot("repeat")
        submit = primary(confirm)
        assert primary(repeat) == submit and not error_visible(repeat)
        # Compare button widths to distinguish the two steps even when the
        # submit button stays at the same origin.
        def action_width(image):
            x, y = submit
            return sum(image.getpixel((col, y - 7)) == (114, 204, 220)
                       for col in range(x, image.width // 2))

        assert action_width(repeat) == action_width(confirm) > action_width(start)
        x11.key("Escape")
        assert action_width(snapshot("back")) == action_width(start)
        assert not vault_created()
        type_text(test_input)
        x11.key("Return")
        # Activate the secondary Back button on the same row as Create.
        x, y = submit
        back = next(col for col in range(x, confirm.width) if confirm.getpixel((col, y - 7)) == (33, 50, 69))
        click((back + 8, y))
        assert action_width(snapshot("mouse-back")) == action_width(start)
        assert not vault_created()
        type_text(test_input)
        x11.key("Return")
        type_text(test_input)
        click(primary(confirm))
        x11.wait_for(vault_created, "temporary vault was not created")
        x11.wait_for(lambda: primary(frame()), "empty vault did not appear")
        empty = snapshot("empty-compact")
        first = primary(empty)
        assert first[1] < primary(start)[1]
        x11.key("Tab")
        x11.key("Down")
        third = primary(snapshot("choose-import"))
        assert third[1] > first[1]
        x11.key("Return")
        assert not primary(snapshot("import"))
        x11.key("Escape")
        x11.key("Tab", "Shift_L")
        x11.key("Up")
        resize(1080, 684)
        empty = snapshot("empty")
        click(primary(empty))
        assert not primary(snapshot("add"))
        x11.key("Escape")
        x11.key("l", "Shift_L")
        locked = snapshot("locked")
        assert primary(locked)[1] > primary(empty)[1]
        resize(450, 360)
        assert primary(snapshot("locked-compact"))
        type_text(test_input)
        x11.key("Return")
        x11.wait_for(lambda: primary(frame()), "empty vault did not reopen")
        resize(612, 432)
        reopened = snapshot("reopened")
        assert primary(reopened) == first
        click((first[0], first[1] + 3 * (third[1] - first[1]) // 2))
        assert primary(snapshot("relocked"))[1] > first[1]
        assert len(list(home.glob("**/otp/codes.json"))) == 1
        print("OTP setup, validation, duplicate Enter, empty actions, lock and reopen passed")
    finally:
        app.terminate()
        app.wait(timeout=6)
        screen.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        verify(str(Path(sys.argv[1]).resolve()), Path(tmp),
               Path(sys.argv[2]) if len(sys.argv) > 2 else None)
