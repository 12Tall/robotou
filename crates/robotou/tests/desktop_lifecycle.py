"""Exercise the real tray and update path with a disposable executable and profile."""
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile

import desktop_tray as tray


def verify(home, binary):
    config = home / "config"
    config.mkdir()
    (config / "config.toml").write_text(
        '[ui]\nlanguage="en"\n[desktop]\ncalendar_wallpaper=false\n[update]\ncheck=false\nauto=false\n')
    env = {k: os.environ[k] for k in ("PATH", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                      "LD_LIBRARY_PATH", "XDG_RUNTIME_DIR") if k in os.environ}
    env.update(HOME=str(home), ROBOTOU_HOME=str(home), ROBOTOU_DISPLAY="gui", SHELL="/bin/bash",
               XDG_CONFIG_HOME=str(config), ROBOTOU_SINGLE_INSTANCE="1", LANG="C.UTF-8")
    exe = home / "robotou"
    shutil.copyfile(binary, exe)
    exe.chmod(0o755)
    archive = home / f"robotou-{platform.machine()}-unknown-linux-gnu.tar.gz"
    with tarfile.open(archive, "w:gz", compresslevel=1) as package:
        package.add(exe, arcname="robotou")
    with archive.open("rb") as handle:
        digest = hashlib.file_digest(handle, "sha256").hexdigest()
    (home / "SHA256SUMS").write_text(f"{digest}  {archive.name}\n")
    state = home / "data/open-sessions.json"
    marker = home / "data/last-session"

    def request(*args):
        subprocess.run([exe, *args], env=env, cwd=home, check=True, timeout=45)

    def start(*args):
        watcher.item = None
        return subprocess.Popen([exe, "--wait", *args], env=env, cwd=home)

    def quit_tray(proc):
        tray.wait_for(lambda: watcher.item, "tray not registered")
        obj = bus.get_object(watcher.item, "/StatusNotifierItem")
        props = tray.dbus.Interface(obj, "org.freedesktop.DBus.Properties")
        path = props.Get("org.kde.StatusNotifierItem", "Menu")
        menu = tray.dbus.Interface(bus.get_object(watcher.item, str(path)), "com.canonical.dbusmenu")
        _, layout = menu.GetLayout(0, 1, [])
        menu.Event(layout[2][-1][0], "clicked", tray.dbus.Int32(0), 0)
        tray.window()
        tray.key("y")
        assert proc.wait(timeout=20) == 0

    proc = start("--session", "One")
    try:
        tray.window()
        tray.key("Escape")
        request("--session", "Two")
        tray.wait_for(lambda: marker.read_text() == "Two", "second session did not activate")
        tray.window()
        tray.key("Escape")
        request("--session", "One")
        tray.wait_for(lambda: marker.read_text() == "One", "could not switch back")
        tray.window()
        tray.key("Escape")
        quit_tray(proc)
        expected = {"active": "One", "tabs": ["One", "Two"]}
        assert json.loads(state.read_text()) == expected, state.read_text()
        proc = start()
        tray.window()
        tray.key("Escape")
        old = exe.stat().st_ino
        request("update", "--check", "--from", archive)
        assert exe.stat().st_ino == old and proc.poll() is None
        watcher.item = None
        request("update", "--from", archive)
        tray.wait_for(lambda: exe.stat().st_ino != old and
                      os.stat(f"/proc/{proc.pid}/exe").st_ino == exe.stat().st_ino,
                      "updated application did not restart")
        tray.window()
        tray.key("Escape")
        assert marker.read_text() == "One"
        quit_tray(proc)
        assert json.loads(state.read_text()) == expected, state.read_text()
        proc = start("--session", "Two")
        tray.window()
        tray.key("Escape")
        quit_tray(proc)
        assert json.loads(state.read_text()) == {"active": "Two", "tabs": ["Two"]}
        print("Tray quit, selected tab, restart after offline update and explicit session passed")
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=6)


if __name__ == "__main__":
    tray.DBusGMainLoop(set_as_default=True)
    bus = tray.dbus.SessionBus()
    name = tray.dbus.service.BusName(tray.WATCHER, bus=bus, do_not_queue=True)
    watcher = tray.Watcher(name, "/StatusNotifierWatcher")
    tray.screen = tray.display.Display()
    with tempfile.TemporaryDirectory() as directory:
        verify(Path(directory), Path(sys.argv[1]).resolve())
