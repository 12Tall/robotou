"""Run the desktop equivalent of the PTY editor smoke test in an isolated Xvfb."""
import os
from pathlib import Path
import pty
import select
import subprocess
import sys
import tempfile
import termios
import time

import desktop_tray as x11
from PIL import ImageGrab

# The program requests mouse reporting from the real embedded PTY. Record
# the same SGR sequences that a terminal browser would receive.
REPORTER = r"""
import os, select, termios, time, tty
from pathlib import Path
saved = termios.tcgetattr(0)
try:
    tty.setraw(0)
    os.write(1, b"\x1b[?1000h\x1b[?1006h")
    initial = os.get_terminal_size().columns
    Path("ready").write_text(str(initial))
    for _ in range(300):
        if Path("hidden").exists():
            break
        time.sleep(.05)
    os.write(1, b"\x1b[48;2;22;166;97m            \x1b[0m")
    Path("printed").touch()
    # A restored frame can be visible before the PTY receives the new size.
    for _ in range(200):
        if 0 < os.get_terminal_size().columns < initial:
            Path("resized").touch()
            break
        time.sleep(.05)
    if select.select([0], [], [], 15)[0]:
        key = os.read(0, 1)
        Path("restored").write_text(f"{key.hex()} {os.get_terminal_size().columns}")
    data = b""
    # XTest synthesizes both a press and release. Depending on XInput,
    # both can be reported as wheel deltas. Read through the right scroll.
    while b"\x1b[<67;" not in data and select.select([0], [], [], 10)[0]:
        data += os.read(0, 128)
    Path("mouse.log").write_bytes(data)
finally:
    os.write(1, b"\x1b[?1000l\x1b[?1006l")
    termios.tcsetattr(0, termios.TCSANOW, saved)
"""


def type_text(text):
    for ch in text:
        x11.key({" ": "space", ".": "period", "-": "minus"}.get(ch, ch))


def copy_in_editor(note):
    import gi
    gi.require_version("Gtk", "3.0")
    from gi.repository import Gtk, Gdk

    clipboard = Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD)
    prefix = "剪贴板 · X11\n第二行 "
    expected = prefix + note.read_text()
    clipboard.set_text(prefix, -1)
    x11.key("Home")
    x11.key("v", "Control_L")
    x11.key("s", "Control_L")
    x11.wait_for(lambda: note.read_text() == expected, "X11 clipboard paste/save failed")
    x11.key("a", "Control_L")
    x11.key("c", "Control_L")
    x11.wait_for(lambda: clipboard.wait_for_text() == expected, "X11 clipboard copy failed")
    return clipboard


def edit_in_terminal(args, project, env):
    """Reopen the desktop session with no display and save through the VT interface."""
    env = dict(env, TERM="xterm-256color")
    for name in ("DISPLAY", "WAYLAND_DISPLAY", "ROBOTOU_DISPLAY"):
        env.pop(name, None)
    master, slave = pty.openpty()
    termios.tcsetwinsize(slave, (36, 120))
    try:
        app = subprocess.Popen(args, cwd=project, env=env, stdin=slave, stdout=slave, stderr=slave)
    finally:
        os.close(slave)

    def read_until(marker):
        deadline = time.monotonic() + 15
        data = bytearray()
        while marker not in data:
            assert time.monotonic() < deadline, f"missing terminal text {marker!r}"
            if select.select([master], [], [], .1)[0]:
                data.extend(os.read(master, 32768))

    try:
        read_until(b"edited-desktop-marker")
        # Wait for the first terminal frame to finish before sending keys.
        time.sleep(.5)
        os.write(master, b"\x1b[H")
        time.sleep(.15)
        os.write(master, b"tui-")
        time.sleep(.15)
        os.write(master, b"\x13")
        deadline = time.monotonic() + 6
        note = project / "notes.txt"
        while note.read_text() != "tui-edited-desktop-marker\n":
            assert time.monotonic() < deadline, "TUI save failed"
            if select.select([master], [], [], .1)[0]:
                os.read(master, 32768)
        os.write(master, b"\x1bq")
        read_until(b"Quit robotou?")
        os.write(master, b"y")
        read_until(b"\x1b[?1049l")
        assert app.wait(timeout=10) == 0
        print("desktop to TUI session, edit and save passed", flush=True)
    finally:
        os.close(master)
        if app.poll() is None:
            app.terminate()
            app.wait(timeout=5)


def verify(executable, home):
    project = home / "project"
    project.mkdir()
    note = project / "notes.txt"
    note.write_text("desktop-marker\n")
    (project / "wheel").write_text(REPORTER)
    config = home / "config"
    config.mkdir()
    (config / "config.toml").write_text("[desktop]\ntray = false\ncalendar_wallpaper = false\n")
    (config / "keymap.toml").write_text("""
[[bind]]
key = "ctrl+0"
command = "goto.file"
[[bind]]
key = "ctrl+shift+v"
command = "editor.undo"
when = "editor"
""")
    env = dict(os.environ, HOME=str(home), ROBOTOU_HOME=str(home), ROBOTOU_DISPLAY="gui",
               SHELL="/bin/bash", XDG_CONFIG_HOME=str(config), WINIT_X11_SCALE_FACTOR="1")
    for name in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "ROBOTOU_SINGLE_INSTANCE",
                 "ROBOTOU_SERVER_DIR", "ROBOTOU_DRAFT_KEY_FILE"):
        env.pop(name, None)
    screen = x11.screen = x11.display.Display()
    args = [executable, "--session", "desktop-smoke"]

    def start(fresh):
        app = subprocess.Popen(args + (["--fresh"] if fresh else []), env=env, cwd=project)
        try:
            win = x11.window()
            win.configure(width=1280, height=800)
            screen.sync()
            x11.wait_for(lambda: ImageGrab.grab(xdisplay=os.environ["DISPLAY"],
                         bbox=(0, 0, 200, 18)).getbbox(), "empty workspace")
            x11.key("Escape")
            return app
        except BaseException:
            app.terminate()
            app.wait(timeout=5)
            raise

    def stop(app):
        if app.poll() is None:
            app.terminate()
            app.wait(timeout=5)

    def quit_app(app):
        x11.key("q", "Alt_L")
        time.sleep(.25)
        x11.key("y")
        assert app.wait(timeout=10) == 0

    app = start(True)
    try:
        x11.key("0", "Control_L")
        type_text("notes")
        time.sleep(.6)
        x11.key("Return")
        time.sleep(.5)
        x11.key("x")
        x11.key("v", "Control_L", "Shift_L")
        type_text("edited-")
        x11.key("s", "Control_L")
        x11.wait_for(lambda: note.read_text() == "edited-desktop-marker\n",
                     "remapped file search, scoped undo or save failed")
        print("remapped search, undo and save passed", flush=True)
        # The key repeats from X11 must not count as the deliberate second
        # press that confirms quitting.
        keys = [screen.keysym_to_keycode(x11.XK.string_to_keysym(k)) for k in ("Alt_L", "q")]
        for code in keys:
            x11.xtest.fake_input(screen, x11.X.KeyPress, code)
        screen.sync()
        time.sleep(1.4)
        for code in reversed(keys):
            x11.xtest.fake_input(screen, x11.X.KeyRelease, code)
        screen.sync()
        assert app.poll() is None, "holding quit confirmed the prompt"
        x11.key("Escape")
        quit_app(app)
        assert (home / "data/sessions/desktop-smoke.json").is_file()
        print("quit repeat, cancel and session save passed", flush=True)
    finally:
        stop(app)

    edit_in_terminal(args, project, env)
    x11.DBusGMainLoop(set_as_default=True)
    bus = x11.dbus.SessionBus()
    name = x11.dbus.service.BusName(x11.WATCHER, bus=bus, do_not_queue=True)
    watcher = x11.Watcher(name, "/StatusNotifierWatcher")
    (config / "config.toml").write_text("[desktop]\ntray = true\ncalendar_wallpaper = false\n")
    app = start(False)
    try:
        x11.wait_for(lambda: watcher.item and watcher.ready, "tray not registered")
        x11.key("Home")
        type_text("restored-")
        x11.key("s", "Control_L")
        x11.wait_for(lambda: note.read_text() == "restored-tui-edited-desktop-marker\n",
                     "restored session did not reopen the file")
        print("session restore passed", flush=True)
        clipboard = copy_in_editor(note)
        x11.key("4", "Alt_L")
        time.sleep(1.5)
        type_text("python3 wheel")
        x11.key("Return")
        x11.wait_for((project / "ready").exists, "terminal did not start the mouse reporter")
        x11.close(x11.windows()[0])
        x11.wait_for(lambda: not x11.windows(), "terminal window did not hide")
        assert clipboard.wait_for_text() == note.read_text(), "clipboard lost while in tray"
        print("X11 multilingual clipboard and tray retention passed", flush=True)
        (project / "hidden").touch()
        x11.wait_for((project / "printed").exists, "PTY stopped in tray")
        item = bus.get_object(watcher.item, "/StatusNotifierItem")
        x11.dbus.Interface(item, "org.kde.StatusNotifierItem").Activate(0, 0)
        win = x11.window()
        win.configure(width=960, height=720)
        screen.sync()

        def restored_output():
            frame = ImageGrab.grab(xdisplay=os.environ["DISPLAY"], bbox=(0, 380, 960, 720))
            return sum(n for n, color in frame.getcolors(1 << 20) if color == (22, 166, 97)) > 500

        x11.wait_for((project / "resized").exists, "PTY did not receive the narrower window size")
        x11.wait_for(restored_output, "missing terminal output written while hidden")
        x11.key("z")
        restored = project / "restored"
        x11.wait_for(restored.exists, "terminal did not regain keyboard focus")
        key, width = restored.read_text().split()
        initial = int((project / "ready").read_text())
        assert key == "7a" and 0 < int(width) < initial, (key, width, initial)
        print("tray output, PTY resize and focus passed", flush=True)
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=550, y=620)
        for button in (6, 7):
            for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
                x11.xtest.fake_input(screen, event, button)
        screen.sync()
        log = project / "mouse.log"
        x11.wait_for(log.exists, "no terminal mouse output")
        data = log.read_bytes()
        assert data.startswith(b"\x1b[<66;") and b"M\x1b[<67;" in data, repr(data)
        print("terminal horizontal scrolling passed", flush=True)
        quit_app(app)
    finally:
        stop(app)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        verify(str(Path(sys.argv[1]).resolve()), Path(directory))
