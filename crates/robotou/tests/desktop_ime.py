"""Run under a private dbus-run-session and Xvfb. Exercise XIM via a temporary IBus engine."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile

import gi
from PIL import ImageGrab

import desktop_tray as x11

gi.require_version("IBus", "1.0")
from gi.repository import IBus


class Engine(IBus.Engine):
    location = None

    def do_set_cursor_location(self, x, y, width, height):
        self.location = (x, y)


def verify(executable, home):
    IBus.init()
    bus = IBus.Bus.new()
    x11.wait_for(bus.is_connected, "IBus did not start")
    factory = IBus.Factory.new(bus.get_connection())
    engines = []

    def create(_, name):
        engine = Engine(connection=bus.get_connection(),
                        object_path=f"/org/freedesktop/IBus/Engine/Test{len(engines)}")
        engines.append(engine)
        return engine

    factory.connect("create-engine", create)
    component = IBus.Component.new("org.freedesktop.IBus.RobotouTest", "test", "1", "MIT", "test", "", "", "")
    component.add_engine(IBus.EngineDesc.new("robotou-test", "robotou", "test", "zh", "MIT", "test", "", "us"))
    assert bus.register_component(component)
    bus.set_global_engine_async("robotou-test", 5000, None, None)
    x11.wait_for(lambda: engines, "test engine was not loaded")

    x11.screen = x11.display.Display()
    work = home / "work"
    work.mkdir()
    (work / "notes.txt").write_text("hello")
    (home / "config" / "config.toml").write_text("[desktop]\ntray = false\ncalendar_wallpaper = false\n")
    app = subprocess.Popen([executable, "--fresh", str(work)])
    try:
        win = x11.window()
        win.configure(width=800, height=480)
        x11.screen.sync()
        x11.key("Escape")
        x11.key("n", "Alt_L")
        engine = engines[-1]
        x11.wait_for(lambda: engine.location and engine.location[0] > 0, "no search input")
        x, y = engine.location

        def check(offset, preedit):
            expected = x + offset * 9
            assert app.poll() is None
            if engine.location != (expected, y):
                # Winit processes queued XIM spot requests on the next X
                # event. Our engine emits updates without a physical key.
                win.send_event(x11.protocol.event.Expose(window=win, x=0, y=0, width=800, height=480, count=0))
                x11.screen.sync()
                return False
            line = ImageGrab.grab(xdisplay=os.environ["DISPLAY"], bbox=(0, y, 800, y + 18))
            blue = (145, 219, 255)
            # Native IME anchor and on-screen caret must agree. Check that
            # cancelling or committing also removes the preedit underline.
            caret = all(line.getpixel((expected, row)) == blue for row in range(18))
            underline = line.getpixel((x + 3, 17)) == blue
            return caret and underline == preedit

        x11.wait_for(lambda: check(0, False), "missing search caret")
        # ibus-x11 reports the end of each preedit. Test both growth and
        # deletion, with wide Han characters mixed with narrow pinyin.
        for text, columns in [("中文", 4), ("中文pin", 7), ("中文pi", 6)]:
            engine.update_preedit_text(IBus.Text.new_from_string(text), len(text), True)
            x11.wait_for(lambda: check(columns, True), f"wrong preedit column for {text}")
        engine.update_preedit_text(IBus.Text.new_from_string(""), 0, False)
        x11.wait_for(lambda: check(0, False), "cancel left stale composition")
        engine.commit_text(IBus.Text.new_from_string("中文"))
        x11.wait_for(lambda: check(4, False), "commit did not advance by two wide characters")
        x11.key("BackSpace")
        x11.wait_for(lambda: check(2, False), "unexpected committed text length")
        print("XIM preedit, cursor positions, cancellation and commit passed")
    finally:
        app.terminate()
        app.wait(timeout=5)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        home = Path(directory)
        (home / "config").mkdir()
        os.environ.update(HOME=directory, XDG_CONFIG_HOME=directory + "/config",
                          XDG_RUNTIME_DIR=directory, XDG_CACHE_HOME=directory, XDG_DATA_HOME=directory,
                          GSETTINGS_BACKEND="memory", GIO_USE_VFS="local", ROBOTOU_HOME=directory,
                          ROBOTOU_DISPLAY="gui", XMODIFIERS="@im=ibus", LC_ALL="C.UTF-8",
                          WINIT_X11_SCALE_FACTOR="1")
        for key in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "IBUS_ADDRESS", "IBUS_ADDRESS_FILE"):
            os.environ.pop(key, None)
        daemon = subprocess.Popen(["ibus-daemon", "-s", "-x", "-E", "disable", "-t", "none"])
        try:
            x11.wait_for(lambda: list((home / "config/ibus/bus").glob("*")), "no private IBus address")
            verify(sys.argv[1], home)
        finally:
            daemon.terminate()
            daemon.wait(timeout=5)
