"""Test the screenshot shortcut and real system clipboard on an isolated X display."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

import gi
import desktop_tray as x11

gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, Gdk


def verify(executable, home):
    project = home / "project"
    project.mkdir()
    config = home / "config"
    config.mkdir()
    (config / "config.toml").write_text('[ui]\nlanguage="en"\n[desktop]\ntray=true\ncalendar_wallpaper=false\n')
    env = {k: os.environ[k] for k in ("PATH", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                     "LD_LIBRARY_PATH", "XDG_RUNTIME_DIR") if k in os.environ}
    env.update(HOME=str(home), ROBOTOU_HOME=str(home), XDG_CONFIG_HOME=str(config),
               ROBOTOU_DISPLAY="gui", WINIT_X11_SCALE_FACTOR="1", ROBOTOU_SINGLE_INSTANCE="0",
               LANG="C.UTF-8", SHELL="/bin/bash")
    screen = x11.screen = x11.display.Display()
    x11.DBusGMainLoop(set_as_default=True)
    bus = x11.dbus.SessionBus()
    name = x11.dbus.service.BusName(x11.WATCHER, bus=bus, do_not_queue=True)
    watcher = x11.Watcher(name, "/StatusNotifierWatcher")
    app = subprocess.Popen([executable, "--wait", "--fresh", str(project)], env=env)
    try:
        win = x11.window()
        win.configure(width=1360, height=820)
        screen.sync()
        x11.key("Escape")
        x11.wait_for(lambda: watcher.item and watcher.ready, "tray not registered")
        item = bus.get_object(watcher.item, "/StatusNotifierItem")
        props = x11.dbus.Interface(item, "org.freedesktop.DBus.Properties")

        def prop(field):
            return props.Get("org.kde.StatusNotifierItem", field, byte_arrays=True)

        x11.wait_for(lambda: not prop("ToolTip")[3], "initial notifications did not expire")
        original = prop("IconPixmap")[0][2]
        x11.key("a", "Control_L", "Alt_L")
        x11.wait_for(lambda: any(w.get_wm_name() == "Robotou Capture" for w in x11.windows()),
                     "Ctrl+Alt+A did not open capture")
        time.sleep(.35)
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=150, y=120)
        x11.xtest.fake_input(screen, x11.X.ButtonPress, 1)
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=580, y=450)
        x11.xtest.fake_input(screen, x11.X.ButtonRelease, 1)
        screen.sync()
        time.sleep(.25)
        x11.key("Return")
        clipboard = Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD)
        image = x11.wait_for(clipboard.wait_for_image, "no image on the clipboard")
        assert (image.get_width(), image.get_height()) == (430, 330)
        assert x11.windows() == [win]
        print("Screenshot shortcut, drag, keyboard copy and PNG clipboard passed")
        x11.wait_for(lambda: "Screenshot" in prop("ToolTip")[3], "missing tray source")
        assert "1 pending" in prop("Title") and "copied" not in prop("Title")
        x11.wait_for(lambda: prop("IconPixmap")[0][2] != original, "missing tray dot")
        x11.wait_for(lambda: prop("IconPixmap")[0][2] == original, "no blink")
        x11.wait_for(lambda: prop("IconPixmap")[0][2] != original, "blink stopped early")
        x11.wait_for(lambda: not prop("ToolTip")[3], "expired message still in tray")
        time.sleep(.8)
        assert prop("Title") == "Robotou" and prop("IconPixmap")[0][2] == original
        print("Tray source, blinking and reset after expiry passed")
    finally:
        app.terminate()
        app.wait(timeout=10)
        screen.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        verify(str(Path(sys.argv[1]).resolve()), Path(directory))
