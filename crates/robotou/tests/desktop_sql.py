"""Exercise the desktop DB console with an isolated SQLite project and X11 clipboard."""
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import time

import gi
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, Gtk
from PIL import ImageGrab
import desktop_tray as x11


QUERY = """SELECT id, project, owner, stage, progress, updated
FROM projects
ORDER BY id;"""


def verify(exe, home, output):
    project = home / "northstar"
    project.mkdir()
    db = project / "studio.db"
    with sqlite3.connect(db) as conn:
        conn.execute("CREATE TABLE projects (id INTEGER PRIMARY KEY, project TEXT, owner TEXT, "
                     "stage TEXT, progress INTEGER, updated TEXT)")
        conn.executemany("INSERT INTO projects VALUES (?,?,?,?,?,?)", [
            (1, "桌面工作区", "Lin", "开发中", 72, "12-22"),
            (2, "日历与待办", "Ming", "待验收", 90, "12-21"),
            (3, "SSH 文件预览", None, "设计中", 25, "12-20"),
            (4, "Git 分支图", "Hana", "已完成", 100, "12-19"),
            (5, "Agent 审批", "Kai", "待验收", 88, "12-18"),
            (6, "邮件阅读器", "Hana", "开发中", 56, "12-17"),
            (7, "终端图片", "Ming", "已完成", 100, "12-16"),
            (8, "托盘与会话", "Lin", "已完成", 100, "12-15"),
        ])
    conn.close()
    original = db.read_bytes()
    config = home / "config"
    config.mkdir()
    (config / "config.toml").write_text(
        '[ui]\nlanguage="zh-CN"\n[desktop]\ntray=false\ncalendar_wallpaper=false\n')
    env = {k: os.environ[k] for k in ("PATH", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                     "LD_LIBRARY_PATH", "XDG_RUNTIME_DIR") if k in os.environ}
    env.update(HOME=str(home), XDG_CONFIG_HOME=str(config), ROBOTOU_HOME=str(home),
               ROBOTOU_DISPLAY="gui", ROBOTOU_SINGLE_INSTANCE="0", LANG="C.UTF-8",
               SHELL="/bin/bash", WINIT_X11_SCALE_FACTOR="1")
    screen = x11.screen = x11.display.Display()
    clipboard = Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD)
    app = subprocess.Popen([exe, "--fresh", str(project)], cwd=project, env=env)

    def snapshot(name):
        time.sleep(.45)
        assert app.poll() is None
        g = window.get_geometry()
        image = ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(0, 0, g.width, g.height))
        if output:
            image.save(output / (name + ".png"))
        return image

    def check_query_state(image, failed):
        # Exclude the log, system load and status bar. An empty result has no red
        # diagnostic and neither state should still highlight the previous row.
        w, h = image.size
        colors = image.crop((w // 3, h // 8, w * 9 // 10, h * 2 // 3)).getcolors(1 << 20)
        assert not any(rgb == (34, 60, 83) for _, rgb in colors), "stale result selection"
        red = sum(n for n, (r, g, b) in colors if r > 220 and g < 150 and b < 155)
        assert (red > 15) == failed, f"unexpected query diagnostic ({red} red pixels)"

    def copy_cell(expected):
        # A page load clears the grid until the query completes. Do not accept
        # a previous copy of the same value or send a sort to an empty grid.
        pending = "waiting for a new grid selection"
        clipboard.set_text(pending, -1)
        Gdk.Display.get_default().sync()

        def copied():
            x11.key("c", "Control_L")
            text = clipboard.wait_for_text()
            if text is None or text == pending:
                return False
            assert text == expected, f"expected cell {expected}, copied {text!r}"
            return True

        x11.wait_for(copied, f"no grid value copied for {expected}")

    def row_bounds(image):
        # The row highlight starts just after the first cell when column 1 is selected.
        selected = (34, 60, 83)
        pixels = image.load()
        # A single anti-aliased glyph elsewhere can match the row color.
        # Require a horizontal band, with several matching pixels per column.
        xs = range(image.width // 4, image.width - 10)
        rows = [y for y in range(image.height // 4, image.height - 80)
                if sum(pixels[x, y] == selected for x in xs) > image.width // 10]
        assert rows and rows[-1] - rows[0] < 40, f"missing or ambiguous selection: {rows}"
        cols = [x for x in xs if sum(pixels[x, y] == selected for y in rows) >= 3]
        return min(cols), max(cols), rows[0], rows[-1]

    def check_wide_badge(image):
        # " 结果 " spans six cells. A trailing cell painted with the strip's
        # background would leave a vertical hole through either Chinese glyph.
        left, _, top, bottom = row_bounds(image)
        height = bottom - top + 1
        y = top - 2 * height
        pixels = image.load()
        columns = [x for x in range(image.width // 4, left + 2 * height)
                   if any(pixels[x, row] == (114, 204, 220) for row in range(y, y + height))]
        assert columns and columns[-1] - columns[0] + 1 == len(columns), "broken CJK focus badge"

    def drag_first_column(image):
        left, _, top, bottom = row_bounds(image)
        height = bottom - top + 1
        # On the header directly above, drag the handle after the first cell.
        x, y = left + height // 4, top - height // 2
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=x, y=y)
        x11.xtest.fake_input(screen, x11.X.ButtonPress, 1)
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=x + height, y=y)
        x11.xtest.fake_input(screen, x11.X.ButtonRelease, 1)
        screen.sync()
        after = row_bounds(snapshot("resized"))[0]
        assert after > left, "drag did not widen the first column"

    def click(x, y):
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=x, y=y)
        for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
            x11.xtest.fake_input(screen, event, 1)
        screen.sync()
        time.sleep(.15)

    def resize(width, height):
        window.configure(width=width, height=height)
        screen.sync()
        time.sleep(.25)

    def paste(text):
        clipboard.set_text(text, -1)
        Gdk.Display.get_default().sync()
        x11.key("v", "Control_L")
        until = time.monotonic() + .4
        x11.wait_for(lambda: time.monotonic() > until, "paste")

    def command(text):
        x11.key("a", "Alt_L")
        for char in text:
            x11.key({" ": "space", ".": "period"}.get(char, char))
        x11.key("Return")
        time.sleep(.3)

    def run(sql):
        x11.key("a", "Control_L")
        paste(sql)
        x11.key("Return", "Control_L")
        time.sleep(.3)

    try:
        window = x11.window()
        resize(1350, 810)
        x11.key("Escape")
        command("db")
        snapshot("empty")
        command("sql connect studio.db")
        snapshot("tree")
        x11.key("Return")
        time.sleep(.35)
        snapshot("connected")
        run(QUERY)
        snapshot("results")
        resize(900, 594)
        compact = snapshot("compact")
        check_wide_badge(compact)
        x11.key("Right")
        copy_cell("桌面工作区")
        _, right, top, bottom = row_bounds(compact)
        click(right - 12, (top + bottom) // 2)
        copy_cell("12-22")
        x11.key("Down")
        copy_cell("12-21")
        resize(1350, 810)
        x11.key("F6")
        run("SELECT absent FROM projects;")
        check_query_state(snapshot("error"), failed=True)
        run("SELECT id FROM projects WHERE id < 0;")
        check_query_state(snapshot("no-rows"), failed=False)
        x11.key("F6")
        run(QUERY)
        drag_first_column(snapshot("retry"))
        copy_cell("1")
        command("sql writable")
        snapshot("confirm")
        x11.key("Escape")
        snapshot("cancel")
        x11.key("F6")
        run("UPDATE projects SET progress = 0;")
        check_query_state(snapshot("readonly"), failed=True)
        command("sql go projects")
        copy_cell("1")
        x11.key("s")
        copy_cell("1")
        ascending = snapshot("ascending")
        left, _, top, bottom = row_bounds(ascending)
        height = bottom - top + 1
        # Click the center of the ID header, clear of the resize handle.
        cell = [x for x in range(ascending.width // 4, left)
                if ascending.getpixel((x, bottom)) == (114, 204, 220)]
        assert cell, "missing active ID cell"
        header = ((cell[0] + cell[-1]) // 2, top - height // 2)
        click(*header)
        descending = snapshot("descending")
        bounds = (cell[0], top, cell[-1] + 1, bottom + 1)
        assert ascending.crop(bounds).tobytes() != descending.crop(bounds).tobytes(), (
            f"first ID did not change after header click at {header}, cell {bounds}")
        copy_cell("8")
        assert db.read_bytes() == original
        print("SQL console, narrow grid, copy, drag, retry, write cancellation and sorting ok")
    finally:
        app.terminate()
        app.wait(timeout=6)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        verify(str(Path(sys.argv[1]).resolve()), Path(tmp),
               Path(sys.argv[2]) if len(sys.argv) > 2 else None)
