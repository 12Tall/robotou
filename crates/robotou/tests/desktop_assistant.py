"""Private X display and loopback-only streaming fixture. No provider or account credentials."""
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
from threading import Thread
import time

from PIL import ImageGrab
import desktop_tray as x11
from desktop_workspace import type_text


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        last = data["messages"][-1]
        if last["role"] == "tool":
            self.server.results.append(last["content"])
            delta = {"content": "已收到操作结果。"}
            reason = "stop"
        else:
            self.server.prompts.append(last["content"])
            name, args = self.server.next
            assert any(tool["function"]["name"] == name for tool in data["tools"])
            delta = {"tool_calls": [{
                "index": 0, "id": f"tool{len(self.server.results)}", "type": "function",
                "function": {"name": name, "arguments": json.dumps(args)},
            }]}
            reason = "tool_calls"
        event = {"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
        payload = ("data: " + json.dumps(event) + "\n\ndata: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


def verify(exe, home, output, server):
    config = home / "config"
    config.mkdir()
    output.mkdir(parents=True, exist_ok=True)
    project = home / "research"
    project.mkdir()
    (config / "config.toml").write_text(
        '[ui]\nlanguage="zh-CN"\n[desktop]\ntray=false\ncalendar_wallpaper=false\n'
        '[vault]\nremember=false\n[addons.memo]\nenabled=true\n[addons.todo]\nenabled=true\n'
        '[addons.calendar]\nenabled=true\n[addons.mail]\nenabled=true\n'
        '[sync]\nenabled=false\ncalendar=true\ntodo=true\nmail=false\n'
        '[agent]\nprovider="local"\n[providers.local]\nkind="openai"\n'
        f'base_url="http://127.0.0.1:{server.server_port}/v1"\n'
        'model="local-review"\napi_key_env=""\n')
    env = {k: os.environ[k] for k in ("PATH", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                     "LD_LIBRARY_PATH", "XDG_RUNTIME_DIR") if k in os.environ}
    env.update(HOME=str(home), ROBOTOU_HOME=str(home), XDG_CONFIG_HOME=str(config),
               SHELL="/bin/bash", LANG="C.UTF-8", ROBOTOU_DISPLAY="gui",
               ROBOTOU_SINGLE_INSTANCE="0", WINIT_X11_SCALE_FACTOR="1")
    screen = x11.screen = x11.display.Display()
    app = subprocess.Popen([exe, "--fresh", str(project)], env=env)
    path = home / "data/memo/local.sqlite3"

    def shot(name):
        time.sleep(.55)
        g = win.get_geometry()
        ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(0, 0, g.width, g.height)).save(output/(name+".png"))

    def approve_by_mouse():
        # Find the bottom-most green approval button in the dock.
        g = win.get_geometry()
        left = g.width - min(360, g.width // 3)
        image = ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(left, 100, g.width, g.height-90))
        for y in range(image.height-1, 0, -1):
            for x in range(image.width):
                r, green, b = image.getpixel((x, y))
                if green > 150 and green-r > 40 and green-b > 25:
                    x11.xtest.fake_input(screen, x11.X.MotionNotify, x=left+x, y=y+100)
                    for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
                        x11.xtest.fake_input(screen, event, 1)
                    screen.sync()
                    return
        raise AssertionError("missing approval button")

    def ask(name, args, prompt):
        server.next = (name, args)
        type_text(prompt)
        x11.key("Return")
        time.sleep(.5)

    def result(n):
        x11.wait_for(lambda: len(server.results) >= n, "no reply")
        time.sleep(.4)
        return server.results[n-1]

    try:
        win = x11.window()
        win.configure(width=1350, height=810)
        screen.sync()
        time.sleep(.3)
        x11.key("Escape")
        x11.key("a", "Alt_L")
        type_text("sync center")
        x11.key("Return")
        shot("sync")
        x11.key("F5")
        time.sleep(.8)
        shot("sync-result")
        win.configure(width=468, height=432)
        screen.sync()
        x11.key("Down")
        x11.key("Up")
        shot("sync-compact")
        x11.key("Escape")
        win.configure(width=1350, height=810)
        screen.sync()
        time.sleep(.3)
        x11.key("9", "Alt_L")
        time.sleep(.35)
        x11.key("Right", "Alt_L")
        x11.key("0", "Alt_L")
        shot("start")
        note = {"title": "周会 · 模型评审", "body": "## 本周结论\n\n- 验证集误差下降\n- 学习率 $a=0.01$"}
        ask("memo_save", note, "save memo")
        shot("approval")
        x11.key("a")
        assert not server.results and not path.exists()
        approve_by_mouse()
        assert "saved" in result(1), server.results
        with sqlite3.connect(path) as db:
            assert db.execute("SELECT title,body FROM memos").fetchall() == [(note["title"], note["body"])]
        ask("personal_list", {"module": "memo"}, "titles")
        rows = result(2)
        assert note["title"] in rows and "学习率" not in rows, rows
        ask("personal_read", {"module": "memo", "id": 1}, "read memo")
        win.configure(width=900, height=594)
        shot("narrow")
        x11.key("Escape")
        assert "rejected" in result(3)
        ask("personal_read", {"module": "memo", "id": 1}, "read memo")
        x11.key("Return")
        assert "学习率" in result(4)
        ask("todo_save", {"title":"检查误差","priority":1}, "add task")
        x11.key("Return")
        assert "saved" in result(5)
        ask("calendar_save", {"title":"团队复盘","start":"2027-01-15 09:00"}, "save event")
        shot("event")
        x11.key("Return")
        assert "saved" in result(6)
        win.configure(width=1350, height=810)
        screen.sync()
        time.sleep(.4)
        type_text("review")
        x11.key("a", "Alt_L")
        type_text("memo")
        x11.key("Return")
        time.sleep(.4)
        server.next = ("personal_read", {"module": "memo", "id": 1})
        x11.key("a")
        shot("handoff")
        # Choosing the same request again via the pane menu must not send or duplicate it.
        x11.key("a", "Alt_L")
        type_text("memo")
        x11.key("Return")
        time.sleep(.35)
        x11.key("F10", "Shift_L")
        shot("memo-actions")
        x11.key("a")
        time.sleep(.3)
        assert len(server.prompts) == 6
        x11.key("Return")
        x11.wait_for(lambda: len(server.prompts) == 7, "no memo draft")
        prompt = server.prompts[-1]
        assert "review" in prompt and prompt.count("#1") == 1, prompt
        assert note["title"] not in prompt and "学习率" not in prompt, prompt
        time.sleep(.5)
        x11.key("Escape")
        assert "rejected" in result(7)
        # The agent created one private task. Add a minimal read-only snapshot
        # of the three cloud states in this test's temporary profile.
        with sqlite3.connect(home / "data/todo/local.sqlite3") as db:
            assert db.execute("SELECT count(*) FROM tasks").fetchone() == (1,)
            db.executescript("""
                CREATE TABLE todo_scope(singleton INTEGER PRIMARY KEY, list TEXT);
                INSERT INTO todo_scope VALUES(1,'fixture');
                CREATE TABLE todo_lists(name TEXT PRIMARY KEY, cutoff INTEGER, enabled INTEGER);
                INSERT INTO todo_lists VALUES('',0,1);
                CREATE TABLE todo_link(local INTEGER PRIMARY KEY, remote TEXT, sent TEXT, bucket TEXT);
                INSERT INTO tasks(id,title,tags,priority) VALUES
                    (2,'Draft','',2),(3,'Pending','',2),(4,'Project','',2),
                    (5,'Review','',2),(6,'Planning','',2),(7,'Schedule','',2);
                INSERT INTO todo_link VALUES
                    (2,NULL,NULL,NULL),(3,NULL,NULL,NULL),(4,NULL,'pending',''),
                    (5,'a',NULL,''),(6,'b',NULL,''),(7,'c',NULL,'');
            """)
        x11.key("a", "Alt_L")
        type_text("sync center")
        x11.key("Return")
        shot("sync-local-calendar")
        x11.key("Down")
        shot("sync-todo")
        win.configure(width=468, height=432)
        screen.sync()
        x11.key("Up")
        x11.key("Down")
        shot("sync-todo-compact")
        x11.key("Escape")
        print("Personal tools, title projection, approval, rejection, task and calendar passed")
    finally:
        app.terminate()
        app.wait(timeout=6)
        screen.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, HTTPServer(("127.0.0.1", 0), Provider) as server:
        server.results = []
        server.prompts = []
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            verify(str(Path(sys.argv[1]).resolve()), Path(tmp), Path(sys.argv[2]), server)
        finally:
            server.shutdown()
