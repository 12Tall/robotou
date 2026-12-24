"""Exercise the app and the offline memo editor using an isolated profile."""
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import time
from PIL import ImageGrab
import desktop_tray as x11


def verify(exe, home, output):
    project = home / "work"
    project.mkdir()
    output.mkdir(parents=True, exist_ok=True)
    config = home / "config"
    config.mkdir()
    (config / "config.toml").write_text(
        '[ui]\nlanguage="zh-CN"\n[desktop]\ntray=false\ncalendar_wallpaper=false\n'
        '[vault]\nremember=false\n[addons.memo]\nenabled=true\n')
    path = home / "data/memo/local.sqlite3"
    path.parent.mkdir(parents=True)
    body = r"""## 模型评审 · 最小二乘法

对于样本 $(x_i,y_i)$，用 **平方损失** 衡量预测误差。拟合直线为 $y = wx+b$。

$$
J(w,b) = \frac{1}{n}\sum_{i=1}^{n} (wx_i + b - y_i)^2
$$

### 下一步

- 比较训练集与验证集上的误差
- 将学习率设为 $\alpha = 0.01$，检查收敛速度

![图](images/a%20b.png) [附件](notes.txt)

- [x] 检查

| X | Y |
| --- | --- |
| a | b |

> 记录每轮实验的参数和结论，便于复现。
"""
    with sqlite3.connect(path) as db:
        db.execute("CREATE TABLE memos(id INTEGER PRIMARY KEY AUTOINCREMENT, revision INTEGER NOT NULL DEFAULT 1,"
                   "title TEXT NOT NULL,body TEXT NOT NULL,updated INTEGER NOT NULL DEFAULT (unixepoch()))")
        db.execute("INSERT INTO memos(title,body) VALUES(?,?)", ("实验笔记 · 线性回归", body))
        db.executemany("INSERT INTO memos(title, body, updated) VALUES(?,?,unixepoch()-?)", [
            ("模型评审 · 讨论纪要", "## 本周结论\n\n- 收集误差分布\n- 对比两个基线模型", 86400),
            ("数据集清理清单", "- 缺失值\n- 重复行", 172800),
            ("论文阅读 · 梯度下降", "复习收敛条件。", 345600),
        ])
        db.executescript("""
            CREATE TABLE folders(id INTEGER PRIMARY KEY AUTOINCREMENT,name TEXT NOT NULL UNIQUE);
            CREATE TABLE memo_folders(memo INTEGER PRIMARY KEY,folder INTEGER NOT NULL);
            INSERT INTO folders(name) VALUES ('课题研究'), ('项目会议');
            INSERT INTO memo_folders VALUES (2, 2), (3, 1), (4, 1);
        """)
    env = {k: os.environ[k] for k in ("PATH", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                     "LD_LIBRARY_PATH", "XDG_RUNTIME_DIR") if k in os.environ}
    env.update(HOME=str(home), XDG_CONFIG_HOME=str(config), ROBOTOU_HOME=str(home),
               ROBOTOU_DISPLAY="gui", ROBOTOU_SINGLE_INSTANCE="0", LANG="C.UTF-8",
               SHELL="/bin/bash", WINIT_X11_SCALE_FACTOR="1")
    env.update(ROBOTOU_PREVIEW_PYTHON="/usr/bin/false", ROBOTOU_MEMO_PYTHON="/usr/bin/false")
    screen = x11.screen = x11.display.Display()
    app = subprocess.Popen([exe, "--wait", "--fresh", str(project)], cwd=project, env=env)

    def click(win, x, y):
        xy = screen.screen().root.translate_coords(win, x, y)
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=xy.x, y=xy.y)
        for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
            x11.xtest.fake_input(screen, event, 1)
        screen.sync()
        time.sleep(.2)

    def capture(win):
        g = win.get_geometry()
        xy = screen.screen().root.translate_coords(win, 0, 0)
        return ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(xy.x, xy.y, xy.x+g.width, xy.y+g.height))

    def shot(name, win):
        time.sleep(.4)
        if name in ("list", "compact"):
            def ready():
                image = capture(win)
                colors = dict((rgb, n) for n, rgb in image.getcolors(1 << 20))
                # The Markdown heading underline is present only in the rich page.
                return image if colors.get((52, 71, 94), 0) > 250 and colors.get((255, 255, 255), 0) < 3000 else None
            image = x11.wait_for(ready, "Markdown page never appeared inside the memo pane")
        else:
            image = capture(win)
        image.save(output/(name+".png"))

    try:
        win = x11.window()
        win.configure(width=1240, height=760)
        x11.key("Escape")
        x11.key("a", "Alt_L")
        for c in "memo":
            x11.key(c)
        x11.key("Return")
        shot("list", win)
        win.configure(width=610, height=540)
        screen.sync()
        time.sleep(.3)
        x11.key("space")
        shot("compact", win)
        x11.key("Escape")
        win.configure(width=1240, height=760)
        screen.sync()
        time.sleep(.3)
        x11.key("Return")
        time.sleep(2)
        shot("state", win)
        editor = x11.wait_for(lambda: next((w for w in x11.windows() if w.id != win.id), None), "no editor")
        editor.set_input_focus(x11.X.RevertToParent, x11.X.CurrentTime)
        screen.sync()
        shot("memo", editor)
        x11.key("m", "Control_L")
        shot("source", editor)
        x11.key("m", "Control_L")
        x11.key("s", "Control_L")
        time.sleep(.45)
        assert db.execute("SELECT revision,body FROM memos WHERE id=1").fetchone() == (2,body)
        # A real visual edit must preserve both formula types when serialized.
        x11.key("End", "Control_L")
        x11.key("Return")
        x11.key("q")
        x11.key("s", "Control_L")
        time.sleep(.5)
        rev, saved = db.execute("SELECT revision,body FROM memos WHERE id=1").fetchone()
        assert all(part in saved for part in ("![图](images/a%20b.png)", "[附件](notes.txt)", "[x]", "检查", "| X")), saved
        assert rev == 3 and "q" in saved and "$y = wx+b$" in saved and r"\frac{1}{n}" in saved, saved
        x11.key("Escape")
        x11.wait_for(lambda: len(x11.windows()) == 1, "editor still open")
        win.set_input_focus(x11.X.RevertToParent, x11.X.CurrentTime)
        screen.sync()
        time.sleep(.7)
        x11.key("n")
        editor = x11.wait_for(lambda: next((w for w in x11.windows() if w.id != win.id), None), "create failed")
        editor.set_input_focus(x11.X.RevertToParent, x11.X.CurrentTime)
        screen.sync()
        time.sleep(1.1)
        for char in "proof":
            x11.key(char)
        x11.key("Return")
        click(editor, 472, 74)
        x11.key("x")
        x11.key("6", "Shift_L")
        x11.key("2")
        shot("formula", editor)
        x11.key("Return")
        time.sleep(.3)
        x11.key("s", "Control_L")
        time.sleep(.4)
        shot("created", editor)
        row = db.execute("SELECT title,body FROM memos ORDER BY id DESC LIMIT 1").fetchone()
        assert row[0] == "proof" and "$x^2$" in row[1], row
        x11.key("Escape")
        x11.wait_for(lambda: len(x11.windows()) == 1, "editor still open")
        win.set_input_focus(x11.X.RevertToParent, x11.X.CurrentTime)
        screen.sync()
        time.sleep(.9)
        x11.key("Down")
        x11.key("Return")
        editor = x11.wait_for(lambda: next((w for w in x11.windows() if w.id != win.id), None), "reopen failed")
        editor.set_input_focus(x11.X.RevertToParent, x11.X.CurrentTime)
        screen.sync()
        time.sleep(1.0)
        editor.configure(width=600, height=500)
        shot("memo-narrow",editor)
        db.execute("UPDATE memos SET body='changed elsewhere',revision=revision+1 WHERE id=1")
        db.commit()
        x11.key("s", "Control_L")
        shot("conflict",editor)
        assert db.execute("SELECT revision,body FROM memos WHERE id=1").fetchone() == (4,"changed elsewhere")
        x11.key("Escape")
        print("Created memo, inserted formula, switched source, edited WYSIWYG and rejected stale save")
    finally:
        app.terminate()
        app.wait(timeout=6)
        screen.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        verify(str(Path(sys.argv[1]).resolve()), Path(tmp), Path(sys.argv[2]))
