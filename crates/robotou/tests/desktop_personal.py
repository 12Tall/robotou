"""Exercise Mail, Calendar and Todo on a private X display using only local test data."""
import calendar
from datetime import date, timedelta
import os
import sqlite3
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
import time

from PIL import ImageGrab
import desktop_tray as x11


def verify(exe, home, output):
    if output:
        output.mkdir(parents=True, exist_ok=True)
    project = home / "northstar"
    project.mkdir()
    config = home / "config"
    config.mkdir()
    (config / "config.toml").write_text(
        '[ui]\nlanguage="zh-CN"\n[desktop]\ntray=false\ncalendar_wallpaper=false\n'
        '[vault]\nremember=false\n[addons.calendar]\nenabled=true\n[addons.todo]\nenabled=true\n')
    events = x11.fixture(home)

    def records(path, query):
        with sqlite3.connect(path) as db:
            return db.execute(query).fetchall()

    initial = records(events, "SELECT spec FROM events ORDER BY id")
    today = date.today()
    tasks = home / "data/todo/local.sqlite3"
    tasks.parent.mkdir()
    with sqlite3.connect(tasks) as db:
        db.execute("CREATE TABLE tasks(id INTEGER PRIMARY KEY AUTOINCREMENT, revision INTEGER NOT NULL DEFAULT 1,"
                   "title TEXT NOT NULL,due TEXT,priority INTEGER NOT NULL,tags TEXT NOT NULL,done INTEGER NOT NULL DEFAULT 0)")
        for title, offset, priority, tags in [
                ("确认发布清单", -1, 1, "发布"),
                ("整理设计评审记录", 0, 1, "设计"),
                ("核对日历邀请", 0, 2, "协作"),
                ("测试窄窗布局", 1, 2, "桌面"),
                ("准备周报", 3, 3, "协作"),
                ("更新用户手册", None, 3, "文档")]:
            due = None if offset is None else (today + timedelta(days=offset)).isoformat()
            db.execute("INSERT INTO tasks(title,due,priority,tags) VALUES(?,?,?,?)",
                       (title, due, priority, tags))
    env = {k: os.environ[k] for k in ("PATH", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                     "LD_LIBRARY_PATH", "XDG_RUNTIME_DIR") if k in os.environ}
    env.update(HOME=str(home), XDG_CONFIG_HOME=str(config), ROBOTOU_HOME=str(home),
               ROBOTOU_DISPLAY="gui", ROBOTOU_SINGLE_INSTANCE="0", LANG="C.UTF-8",
               SHELL="/bin/bash", WINIT_X11_SCALE_FACTOR="1")
    screen = x11.screen = x11.display.Display()
    app = subprocess.Popen([exe, "--fresh", str(project)], cwd=project, env=env)

    # Keep all agenda assertions and input in grid coordinates at 1x.
    padding = 32  # integrated title and second plugin row

    def frame():
        g = window.get_geometry()
        return ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(0, padding, g.width, g.height))

    def snapshot(name):
        time.sleep(.3)
        assert app.poll() is None
        image = frame()
        if output:
            # Documentation captures omit the host name and live metrics.
            g = window.get_geometry()
            ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(0, 0, g.width, g.height - 40)).save(
                output / (name + ".png"))
        return image

    def resize(width, height):
        window.configure(width=width, height=height)
        screen.sync()
        time.sleep(.2)

    def command(name):
        x11.key("a", "Alt_L")
        for c in name:
            x11.key(c)
        x11.key("Return")
        time.sleep(.35)

    def click(x, y):
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=x, y=y + padding)
        for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
            x11.xtest.fake_input(screen, event, 1)
        screen.sync()
        time.sleep(.18)

    def bar(image, color, length, x0=45, y0=115):
        pixels = image.load()
        for y in range(y0, image.height - 100):
            run = 0
            for x in range(x0, image.width - 54):
                run = run + 1 if pixels[x, y] == color else 0
                if run >= length and pixels[x, y + 1] == color:
                    return x - length + 1, y
        return None

    accent = (114, 204, 220)
    selected = (34, 74, 91)
    field = (33, 50, 69)

    def completed():
        return records(tasks, "SELECT title FROM tasks WHERE done=1 ORDER BY id")

    try:
        window = x11.window()
        resize(1350, 810)
        x11.key("Escape")
        command("calendar")
        wide = snapshot("calendar")
        # The second line of each item (its title) shares the same click target.
        assert wide.getpixel((1250, 168)) == selected
        click(1000, 225)
        x11.wait_for(lambda: frame().getpixel((1250, 203)) == selected,
                     "second agenda title did not select its task")
        x11.key("Up")
        x11.wait_for(lambda: frame().getpixel((1250, 168)) == selected, "first agenda entry")
        resize(810, 540)
        month = snapshot("calendar-compact")
        # The selection is visible both on a date and on its first agenda entry.
        day = bar(month, selected, 70)
        agenda = bar(month, selected, 500)
        assert day and agenda and day[1] < agenda[1], (day, agenda)
        for i in range(4):
            top = agenda[1] + i * 18
            assert len(month.crop((80, top, 350, top + 18)).getcolors(65536)) > 10, i
        # Select the first or second of the month, then jump back to today.
        target = 1 if today.day != 1 else 2
        offset, days = calendar.monthrange(today.year, today.month)
        cell = offset + target - 1
        weeks = (days + offset + 6) // 7
        row_height = (agenda[1] - 162) // weeks
        click(65 + cell % 7 * 99, 153 + cell // 7 * row_height)
        assert bar(frame(), selected, 70) != day
        snapshot("other-date")
        click(244, 117)
        snapshot("date-menu")
        x11.key("Home")
        for _ in range(4):
            x11.key("Down")
        x11.key("Return")
        x11.wait_for(lambda: bar(frame(), selected, 70) == day, "today not restored")
        x11.key("n")
        draft = snapshot("event")
        # A direct command can switch away from an unsaved form. The shared
        # Calendar launcher brings the original form back.
        command("todo")
        assert bar(frame(), selected, 500), "Todo command did not open the list"
        click(765, 9)
        returned = snapshot("event-return")
        assert draft.crop((45, 54, 740, 350)).tobytes() == returned.crop(
            (45, 54, 740, 350)).tobytes(), "switching discarded the form"
        x11.key("Escape")
        x11.key("Escape")
        assert records(events, "SELECT spec FROM events ORDER BY id") == initial
        command("todo")
        todo = snapshot("todo-compact")
        x, y = bar(todo, selected, 500)
        # The first column starts a batch. Esc cancels without writing.
        click(x + 4, y + 8)
        snapshot("todo-selection")
        x11.key("Escape")
        assert not completed()
        # The checkbox completes only the row under the pointer.
        click(x + 13, y + 26)
        x11.wait_for(lambda: completed() == [("整理设计评审记录",)], "wrong task completed")
        snapshot("todo-completed")
        x11.key("4")
        done = snapshot("todo-done")
        dx, dy = bar(done, selected, 500)
        click(dx + 13, dy + 8)
        x11.wait_for(lambda: not completed(), "task not reopened")
        snapshot("todo-reopened")
        x11.key("1")
        # Both view tabs and the calendar checkbox should update the same store.
        time.sleep(.2)
        click(625, 99)
        x11.wait_for(lambda: bar(frame(), selected, 70) == day, "calendar tab did not restore today")
        click(agenda[0] + 31, agenda[1] + 8)
        x11.wait_for(lambda: completed() == [("整理设计评审记录",)], "wrong linked task completed")
        click(320, 99)
        x11.key("4")
        dx, dy = x11.wait_for(lambda: bar(frame(), selected, 500), "missing linked task")
        click(dx + 13, dy + 8)
        x11.wait_for(lambda: not completed(), "linked task not reopened")
        x11.key("1")
        resize(1350, 810)
        snapshot("todo")
        x11.key("Escape")
        command("mail")
        snapshot("mail-create")
        test_input = secrets.token_hex(6)
        for _ in range(2):
            for char in test_input:
                x11.key(char)
            x11.key("Return")
        x11.wait_for(lambda: bar(frame(), accent, 90, x0=360, y0=385),
                     "empty vault not ready")
        snapshot("mail")
        resize(810, 540)
        empty = snapshot("mail-compact")
        add = bar(empty, accent, 70)
        assert add, "missing add account button"
        click(add[0] + 35, add[1] + 8)
        account = snapshot("account")
        address = bar(account, field, 280)
        save = bar(account, accent, 80)
        assert save and address and add[0] < save[0] <= address[0] and save[1] > address[1]
        x, y = save[0], address[1]
        click(x + 145, y + 26)
        assert frame().getpixel((x + 350, y + 24)) == field
        x11.key("x")
        click(x + 220, y + 44)
        microsoft = snapshot("microsoft")
        assert microsoft.crop((x, y + 54, 750, y + 230)).tobytes() != account.crop(
            (x, y + 54, 750, y + 230)).tobytes()
        click(x + 135, y + 44)
        click(save[0] + 25, save[1] + 7)
        invalid = snapshot("invalid")
        assert invalid.getpixel((x + 350, y + 5)) == field
        colors = invalid.crop((x, y - 36, 750, y)).getcolors(65536)
        assert any(r > 220 and g < 150 and b < 155 for n, (r, g, b) in colors)
        click(save[0] + 200, save[1] + 7)
        cancelled = snapshot("cancelled")
        assert bar(cancelled, accent, 70), "mail cancel did not return to empty list"
        assert not any(r > 220 and g < 150 and b < 155 for n, (r, g, b) in
                       cancelled.crop((270, 90, 750, 395)).getcolors(65536))
        x11.key("a", "Shift_L")
        x11.wait_for(lambda: bar(frame(), field, 280) is not None, "keyboard did not open account")
        x11.key("Escape")
        x11.wait_for(lambda: bar(frame(), accent, 70), "keyboard cancel")
        x11.key("Return")
        x11.wait_for(lambda: bar(frame(), field, 280), "Enter did not open account")
        x11.key("Escape")
        print("Mail setup, month agenda, task selection and persistence passed")
    except Exception:
        if app.poll() is None:
            snapshot("failure")
        raise
    finally:
        app.terminate()
        app.wait(timeout=6)
        screen.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        verify(str(Path(sys.argv[1]).resolve()), Path(tmp),
               Path(sys.argv[2]) if len(sys.argv) > 2 else None)
