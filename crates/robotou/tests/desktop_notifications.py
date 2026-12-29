"""Test tray activation under dbus-run-session and Xvfb with a throwaway profile."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

import dbus
import dbus.service
import desktop_tray as x11


def check(binary, home):
    folder = home / "private-project"
    folder.mkdir()
    config = home / "config"
    config.mkdir()
    (config / "config.toml").write_text(
        '[ui]\nlanguage="en"\n[desktop]\ntray=true\ncalendar_wallpaper=false\n')
    # Save produces a real notification with a private session name in its body.
    (config / "keymap.toml").write_text('[[bind]]\nkey="alt+shift+y"\ncommand="session.save"\n')
    env = {k: os.environ[k] for k in ("PATH", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                      "LD_LIBRARY_PATH", "XDG_RUNTIME_DIR") if k in os.environ}
    env.update(HOME=str(home), ROBOTOU_HOME=str(home), XDG_CONFIG_HOME=str(config),
               ROBOTOU_DISPLAY="gui", ROBOTOU_SINGLE_INSTANCE="0", WINIT_X11_SCALE_FACTOR="1",
               SHELL="/bin/bash", LANG="C.UTF-8")

    proc = subprocess.Popen([binary, "--fresh", str(folder)], env=env, cwd=folder)
    try:
        win = x11.window()
        x11.wait_for(lambda: watcher.item and watcher.ready, "tray did not register")
        item = bus.get_object(watcher.item, "/StatusNotifierItem")
        props = dbus.Interface(item, "org.freedesktop.DBus.Properties")
        icon = dbus.Interface(item, "org.kde.StatusNotifierItem")
        path = props.Get("org.kde.StatusNotifierItem", "Menu")
        menu = dbus.Interface(bus.get_object(watcher.item, str(path)), "com.canonical.dbusmenu")

        def entries():
            return {str(entry[1].get("label")): entry[0]
                    for entry in menu.GetLayout(0, 1, [])[1][2]}

        def choose(label):
            menu.Event(entries()[label], "clicked", dbus.Int32(0), 0)

        def selected():
            # Selection background, independent of fonts and text wrapping.
            data = win.get_image(0, 0, win.get_geometry().width, win.get_geometry().height,
                                 x11.X.ZPixmap, 0xffffffff).data
            return data.count(bytes((89, 64, 36, 0))) > 1000

        x11.key("Escape")
        assert list(entries()) == ["Pending notifications", "Show Robotou", "Quit"]
        x11.key("y", "Alt_L", "Shift_L")
        x11.wait_for(lambda: "1 pending" in str(entries()), "no pending tray count")
        assert folder.name not in str(entries())
        assert folder.name not in str(props.Get("org.kde.StatusNotifierItem", "ToolTip"))
        x11.close(win)
        x11.wait_for(lambda: not x11.windows(), "window did not hide")
        icon.Activate(0, 0)
        win = x11.window()
        x11.wait_for(selected, "tray activation did not open the inbox")
        x11.wait_for(lambda: "Pending notifications" in entries(), "unseen count did not clear")
        x11.key("Delete")
        x11.wait_for(lambda: not selected(), "dismiss did not remove the pending item")
        x11.key("Escape")
        x11.key("m", "Alt_L")
        x11.wait_for(selected, "dismiss lost the history entry")
        x11.key("Escape")
        choose("Pending notifications")
        time.sleep(.4)
        assert not selected(), "dismissed item reappeared in the pending list"
        x11.key("Escape")
        choose("Quit")
        time.sleep(.4)
        choose("Pending notifications")
        time.sleep(.4)
        x11.key("Right")
        x11.key("Return")
        assert proc.wait(timeout=15) == 0
        print("Tray privacy, activation, dismissal, history and confirmation passed")
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=8)


if __name__ == "__main__":
    x11.DBusGMainLoop(set_as_default=True)
    bus = dbus.SessionBus()
    name = dbus.service.BusName(x11.WATCHER, bus=bus, do_not_queue=True)
    watcher = x11.Watcher(name, "/StatusNotifierWatcher")
    x11.screen = x11.display.Display()
    with tempfile.TemporaryDirectory() as root:
        check(str(Path(sys.argv[1]).resolve()), Path(root))
