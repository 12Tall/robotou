"""Run under dbus-run-session and Xvfb, with the desktop executable as argv[1]."""
import calendar as dates
import datetime
import os
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib
from Xlib import X, XK, Xatom, display, protocol, error
from Xlib.ext import shape, xtest

WATCHER = "org.kde.StatusNotifierWatcher"


class Watcher(dbus.service.Object):
    item = None
    ready = False

    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="ss", out_signature="v")
    def Get(self, interface, prop):
        assert interface == WATCHER and prop == "IsStatusNotifierHostRegistered"
        self.ready = True
        return dbus.Boolean(True)

    @dbus.service.method(WATCHER, in_signature="s", out_signature="")
    def RegisterStatusNotifierItem(self, item):
        self.item = item


def wait_for(check, message):
    context = GLib.MainContext.default()
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        while context.pending():
            context.iteration(False)
        value = check()
        if value:
            return value
        time.sleep(.05)
    raise AssertionError(message)


def windows():
    active = []
    for win in screen.screen().root.query_tree().children:
        try:
            if win.get_attributes().map_state == X.IsViewable and win.get_geometry().width > 350 and win.get_wm_name() not in ("Robotou Calendar", "Test desktop icons"):
                active.append(win)
        except (error.BadWindow, error.BadDrawable):
            # The UI thread can release a hidden window between X requests.
            continue
    return active


def window():
    win = wait_for(windows, "window did not appear")[0]
    win.set_input_focus(X.RevertToParent, X.CurrentTime)
    screen.sync()
    time.sleep(.8)
    return win


def close(win):
    win.send_event(protocol.event.ClientMessage(
        window=win, client_type=screen.intern_atom("WM_PROTOCOLS"),
        data=(32, [screen.intern_atom("WM_DELETE_WINDOW"), 0, 0, 0, 0])))
    screen.sync()


def key(name, *modifiers):
    codes = [screen.keysym_to_keycode(XK.string_to_keysym(k)) for k in (*modifiers, name)]
    for code in codes:
        xtest.fake_input(screen, X.KeyPress, code)
    for code in reversed(codes):
        xtest.fake_input(screen, X.KeyRelease, code)
    screen.sync()
    time.sleep(.06)


def memory(pid, stage):
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("VmRSS:"):
            print(stage, line, flush=True)


def calendars():
    result = []
    for win in screen.screen().root.query_tree().children:
        try:
            if win.get_attributes().map_state == X.IsViewable and win.get_wm_name() == "Robotou Calendar":
                result.append(win)
        except error.BadWindow:
            continue
    return result


def check_calendar(main):
    cal = wait_for(calendars, "calendar did not appear")[0]
    tree = screen.screen().root.query_tree().children
    assert tree.index(cal) < tree.index(main)
    geo = cal.get_geometry()
    print("calendar", geo.x, geo.y, geo.width, geo.height, geo.depth, flush=True)
    assert (geo.x, geo.y, geo.width, geo.height, geo.depth) == (914, 332, 434, 476, 32)
    assert len(cal.shape_get_rectangles(shape.SK.Input).rectangles) == 2
    assert cal.get_wm_hints().input == 0
    for prop, values in (("_NET_WM_WINDOW_TYPE", ["NORMAL"]),
                         ("_NET_WM_STATE", ["BELOW", "STICKY", "SKIP_TASKBAR", "SKIP_PAGER"])):
        atoms = cal.get_full_property(screen.intern_atom(prop), X.AnyPropertyType).value
        assert all(screen.intern_atom(prop + "_" + value) in atoms for value in values)
    return cal


def check_almanac(cal):
    # Run after the main window uncovers the calendar on Xvfb.
    date = datetime.date.today()
    start, length = dates.monthrange(date.year, date.month)
    step = 252 // max(5, (start + length + 6) // 7)
    for day in range(length):
        week, col = divmod(start + day, 7)
        x = 73 + col * 51
        y = 70 + week * step + (step - 34) // 2
        line = cal.get_image(x - 21, y + 20, 42, 14, X.ZPixmap, 0xffffffff).data
        assert len(set(zip(*[iter(line)] * 4))) > 1, f"no lunar caption on day {day + 1}"
        if day + 1 == date.day:
            dot = cal.get_image(x + 11, y + 7, 4, 4, X.ZPixmap, 0xffffffff).data
            assert dot != cal.get_image(x - 16, y + 7, 4, 4, X.ZPixmap, 0xffffffff).data
    print("lunar captions and today's event marker visible", flush=True)


def double_click_today(cal, modified):
    day = datetime.date.today()
    start, length = dates.monthrange(day.year, day.month)
    step = 252 // max(5, (start + length + 6) // 7)
    row, col = divmod(start + day.day - 1, 7)
    geo = cal.get_geometry()
    xtest.fake_input(screen, X.MotionNotify, x=geo.x + 73 + col * 51,
                     y=geo.y + 70 + row * step + step // 2)
    ctrl = screen.keysym_to_keycode(XK.string_to_keysym("Control_L"))
    if modified:
        xtest.fake_input(screen, X.KeyPress, ctrl)
    for _ in range(2):
        xtest.fake_input(screen, X.ButtonPress, 1)
        xtest.fake_input(screen, X.ButtonRelease, 1)
        screen.sync()
        time.sleep(.10)
    if modified:
        xtest.fake_input(screen, X.KeyRelease, ctrl)
    screen.sync()
    return day


def check_day_editor(cal):
    double_click_today(cal, False)
    time.sleep(.5)
    assert not windows()
    # A desktop icon manager can map a full-screen sibling after login.
    root = screen.screen().root
    icons = root.create_window(0, 0, 1360, 820, 0, X.CopyFromParent)
    icons.change_property(screen.intern_atom("_NET_WM_WINDOW_TYPE"), Xatom.ATOM, 32,
                          [screen.intern_atom("_NET_WM_WINDOW_TYPE_DESKTOP")])
    icons.set_wm_name('Test desktop icons')
    icons.map()
    screen.sync()
    try:
        def above_icons():
            stack = root.query_tree().children
            return stack.index(cal) > stack.index(icons)
        wait_for(above_icons, "calendar covered by desktop icon layer")
        day = double_click_today(cal, True)
        win = window()
    finally:
        icons.destroy()
        screen.sync()
    assert len(windows()) == 1
    assert str(day) in win.get_full_property(screen.intern_atom("_NET_WM_NAME"), X.AnyPropertyType).value.decode()
    if len(sys.argv) > 2:
        from PIL import ImageGrab
        g = win.get_geometry()
        ImageGrab.grab(xdisplay=os.environ["DISPLAY"], bbox=(g.x, g.y, g.x+g.width, g.y+g.height)).save(
            Path(sys.argv[2]).with_name("agenda.png"))
    key("n")
    key("Escape")
    assert windows() == [win]
    key("Escape")
    wait_for(lambda: not windows(), "day window did not close")
    print("Ctrl double-click opened a standalone day editor", flush=True)


def check_work_area(cal):
    # Xvfb has no WM. Emulate a workspace with a top panel, then switch to
    # another with a smaller usable area while the main window is hidden.
    root = screen.screen().root
    area = screen.intern_atom("_NET_WORKAREA")
    desktop = screen.intern_atom("_NET_CURRENT_DESKTOP")

    def geometry():
        g = cal.get_geometry()
        return g.x, g.y, g.width, g.height

    def pixels():
        return cal.get_image(0, 0, 434, 435, X.ZPixmap, 0xffffffff).data

    before = pixels()
    try:
        root.change_property(area, Xatom.CARDINAL, 32, [0, 40, 1360, 740, 80, 60, 1100, 360])
        screen.sync()
        wait_for(lambda: geometry() == (914, 292, 434, 476), "bottom panel overlaps calendar")
        root.change_property(desktop, Xatom.CARDINAL, 32, [1])
        screen.sync()
        wait_for(lambda: geometry() == (862, 72, 306, 336), "calendar did not fit workspace")
        assert len(cal.shape_get_rectangles(shape.SK.Input).rectangles) == 2
        assert calendars() == [cal]
    finally:
        root.delete_property(desktop)
        root.delete_property(area)
        screen.sync()
    wait_for(lambda: geometry() == (914, 332, 434, 476), "calendar did not return to corner")
    wait_for(lambda: pixels() == before, "calendar frame did not recover after resize")
    check_almanac(cal)
    print("calendar tracked panels and workspace changes", flush=True)


def fixture(root):
    path = root / "data/calendar/local.sqlite3"
    path.parent.mkdir(parents=True)
    today = datetime.date.today()
    with sqlite3.connect(path) as db:
        db.execute("CREATE TABLE events(id INTEGER PRIMARY KEY,revision INTEGER DEFAULT 1,"
                   "spec TEXT NOT NULL,last_alert INTEGER)")
        for day, time, title in [(today, "09:30", "产品设计评审"), (today, "14:00", "Sprint planning"),
                                 (today.replace(day=6), "10:00", "Demo"),
                                 (today.replace(day=18), "11:00", "Demo"),
                                 (today.replace(day=27), "11:00", "Demo")]:
            if day == today and title == "Demo":
                continue
            db.execute("INSERT INTO events(spec) VALUES(?)", (f"{day} {time} | {title} | once |",))
    return path


def test(root):
    folder = root / "sample"
    folder.mkdir()
    path = fixture(root)
    config = root / "config/config.toml"
    config.parent.mkdir()
    config.write_text('[ui]\nlanguage = "zh-CN"\n[addons.calendar]\nenabled = true\n')
    env = dict(os.environ, HOME=str(root), ROBOTOU_HOME=str(root), ROBOTOU_DISPLAY="gui",
               XDG_CONFIG_HOME=str(config.parent), SHELL="/bin/bash")
    for name in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "ROBOTOU_SINGLE_INSTANCE"):
        env.pop(name, None)
    executable = str(Path(sys.argv[1]).resolve())
    proc = subprocess.Popen([executable, "--fresh", str(folder)], env=env)
    try:
        win = window()
        assert win.get_wm_class() == ("robotou", "robotou"), win.get_wm_class()
        wait_for(lambda: watcher.item and watcher.ready, "tray not registered")
        item = bus.get_object(watcher.item, "/StatusNotifierItem")
        props = dbus.Interface(item, "org.freedesktop.DBus.Properties")
        icon = props.Get("org.kde.StatusNotifierItem", "IconPixmap")
        assert len(icon[0][2]) == 48 * 48 * 4
        print("tray icon registered", flush=True)
        key("Escape")
        time.sleep(.5)
        calendar = check_calendar(win)
        memory(proc.pid, "startup")
        close(win)
        time.sleep(1)
        wait_for(lambda: not windows(), "window did not hide")
        assert proc.poll() is None
        memory(proc.pid, "hidden")
        assert calendars() == [calendar]
        check_almanac(calendar)

        def agenda_pixels():
            return calendar.get_image(10, 353, 310, 80, X.ZPixmap, 0xffffffff).data

        alpha = calendar.get_image(8, 8, 1, 1, X.ZPixmap, 0xffffffff).data[3]
        assert 0 < alpha < 255, alpha
        before = agenda_pixels()
        with sqlite3.connect(path) as db:
            db.execute("INSERT INTO events(spec) VALUES(?)",
                       (f"{datetime.date.today()} 16:30 | 团队周会 | once |",))
        wait_for(lambda: agenda_pixels() != before, "calendar did not refresh while hidden")
        if len(sys.argv) > 2:
            from PIL import ImageGrab
            ImageGrab.grab(xdisplay=os.environ["DISPLAY"], bbox=(898, 316, 1360, 820)).save(sys.argv[2])
        check_day_editor(calendar)
        check_work_area(calendar)
        geo = calendar.get_geometry()
        xtest.fake_input(screen, X.MotionNotify, x=geo.x + 217, y=geo.y + 20)
        xtest.fake_input(screen, X.ButtonPress, 1)
        xtest.fake_input(screen, X.ButtonRelease, 1)
        screen.sync()
        win = window()
        key("Return")
        for letter in "utc":
            key(letter, "Shift_L")
        key("Return")
        wait_for(lambda: 'world_clocks = "UTC"' in config.read_text(),
                 "gear did not open an editable world clock setting")
        key("Escape")
        close(win)
        wait_for(lambda: not windows(), "calendar settings did not close")
        print("calendar settings opened from the desktop", flush=True)
        dbus.Interface(item, "org.kde.StatusNotifierItem").Activate(0, 0)
        win = window()
        assert calendars() == [calendar]
        print("tray reopened workspace", flush=True)
        close(win)
        wait_for(lambda: not windows(), "second hide failed")
        again = subprocess.run([executable], env=env, capture_output=True, timeout=15, check=True)
        assert b"request accepted" in again.stdout and proc.poll() is None
        win = window()
        assert len(windows()) == 1 and calendars() == [calendar]
        print("second launch restored the first process", flush=True)
        if entry := env.get("ROBOTOU_TEST_DESKTOP"):
            close(win)
            wait_for(lambda: not windows(), "launcher hide failed")
            subprocess.run(["gio", "launch", entry], env=env, cwd=folder, check=True, timeout=10)
            win = window()
            assert proc.poll() is None and len(windows()) == 1 and calendars() == [calendar]
            assert win.get_wm_class() == ("robotou", "robotou")
            print("application menu restored the same workspace", flush=True)
        close(win)
        wait_for(lambda: not windows(), "third hide failed")
        path = props.Get("org.kde.StatusNotifierItem", "Menu")
        menu = dbus.Interface(bus.get_object(watcher.item, str(path)), "com.canonical.dbusmenu")
        _, layout = menu.GetLayout(0, 1, [])
        quit_id = layout[2][-1][0]
        menu.Event(quit_id, "clicked", dbus.Int32(0), 0)
        win = window()
        menu.Event(quit_id, "clicked", dbus.Int32(0), 0)
        time.sleep(.5)
        key("Escape")
        assert proc.poll() is None
        print("tray Quit opened confirmation and Escape kept the process", flush=True)
        close(win)
        wait_for(lambda: not windows(), "fourth hide failed")
        bus.release_name(WATCHER)
        win = window()
        print("watcher disappeared and the window returned", flush=True)
        close(win)
        time.sleep(.8)
        key("Right")
        key("Return")
        assert proc.wait(timeout=15) == 0
        assert not calendars()
        print("normal quit completed", flush=True)

        # Even with an existing database a disabled plugin must not expose titles.
        config.write_text('[desktop]\ntray = false\ncalendar_plain_double_click = true\n[addons.calendar]\nenabled = false\n')
        proc = subprocess.Popen([executable, "--fresh", str(folder)], env=env)
        win = window()
        calendar = check_calendar(win)
        # The old title rows must be gone even if the database still exists.
        win.configure(width=750, height=560)
        screen.sync()
        time.sleep(.4)
        row = calendar.get_image(4, 380, 320, 46, X.ZPixmap, 0xffffffff).data
        assert len(set(zip(*[iter(row)] * 4))) == 1
        double_click_today(calendar, False)
        time.sleep(.4)
        win.set_input_focus(X.RevertToParent, X.CurrentTime)
        screen.sync()
        key("y")
        wait_for(lambda: "enabled = true" in config.read_text(), "calendar enable prompt missing")
        print("Opt-in plain double-click offered to enable Calendar", flush=True)
        key("Escape")
        close(win)
        time.sleep(.8)
        key("Right")
        key("Return")
        assert proc.wait(timeout=15) == 0 and not calendars()

        config.write_text('[desktop]\ntray = false\ncalendar_wallpaper = false\n'
                          '[addons.calendar]\nenabled = true\n')
        proc = subprocess.Popen([executable, "--fresh", str(folder)], env=env)
        win = window()
        time.sleep(.7)
        assert not calendars()
        close(win)
        time.sleep(.8)
        key("Right")
        key("Return")
        assert proc.wait(timeout=15) == 0
        print("calendar opt-out leaves only the workspace", flush=True)
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=5)


if __name__ == "__main__":
    DBusGMainLoop(set_as_default=True)
    bus = dbus.SessionBus()
    name = dbus.service.BusName(WATCHER, bus=bus, do_not_queue=True)
    watcher = Watcher(name, "/StatusNotifierWatcher")
    screen = display.Display()
    with tempfile.TemporaryDirectory() as home:
        test(Path(home))
