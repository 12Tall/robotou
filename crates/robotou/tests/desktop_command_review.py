"""Run reviewed commands on an isolated robotou host via the fake SSH transport."""
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import subprocess
import sys
import tempfile
from threading import Thread
import time

from PIL import ImageGrab

import desktop_tray as x11
from desktop_connections import command
from desktop_ssh_ipv6 import fixture
from desktop_workspace import type_text


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        assert self.path == "/v1/chat/completions"
        messages = json.loads(self.rfile.read(int(self.headers["Content-Length"])))["messages"]
        if messages[-1]["role"] == "tool":
            self.server.results.append(messages[-1]["content"])
            delta = {"content": ["检查完成。", "已取消。", "命令返回非零退出码。"][len(self.server.results)-1]}
            reason = "stop"
        else:
            self.server.count += 1
            script = ["pwd\nwc -l README.txt", "touch skipped.txt", "exit 7"][self.server.count-1]
            args = json.dumps({"command": script, "timeout_secs": 30})
            delta = {"tool_calls": [{"index": 0, "id": f"cmd-{self.server.count}", "type": "function",
                                     "function": {"name": "run_command", "arguments": args}}]}
            reason = "tool_calls"
        data = {"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
        payload = ("data: " + json.dumps(data) + "\n\ndata: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


def verify(exe, home, out, model):
    host, client, env = fixture(exe, home)
    project = host / "northstar"
    out.mkdir(parents=True, exist_ok=True)
    with (client / "config/config.toml").open("a") as config:
        config.write('[agent]\nprovider="local"\n[providers.local]\nkind="openai"\n'
                     f'base_url="http://127.0.0.1:{model.server_port}/v1"\n'
                     'model="command-review"\napi_key_env=""\n')
    screen = x11.screen = x11.display.Display()
    app = subprocess.Popen([exe, "--fresh", "dev:~/northstar"], cwd=client, env=env)

    def shot(name):
        time.sleep(.35)
        assert app.poll() is None
        geom = win.get_geometry()
        img = ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(0, 0, geom.width, geom.height))
        img.save(out / (name + ".png"))

    def read_tab():
        # This display belongs to the test only. Check the actual read-only editor contents.
        import gi
        gi.require_version("Gtk", "3.0")
        from gi.repository import Gtk, Gdk
        clipboard = Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD)
        x11.key("a", "Control_L")
        x11.key("c", "Control_L")
        text = x11.wait_for(clipboard.wait_for_text, "no text copied from the tab")
        x11.key("Home", "Control_L")
        return text

    def focus_agent():
        geom = win.get_geometry()
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=geom.width - 155, y=geom.height - 150)
        for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
            x11.xtest.fake_input(screen, event, 1)
        screen.sync()
        time.sleep(.15)

    def ask(n, text):
        type_text(text)
        x11.key("Return")
        x11.wait_for(lambda: model.count == n, "no proposal")
        time.sleep(.4)
        x11.key("a")
        assert len(model.results) == n-1, "standing approval ran a command"

    def decide(key, n):
        x11.key(key)
        x11.wait_for(lambda: len(model.results) == n, "missing tool response")
        time.sleep(.5)

    try:
        win = x11.window()
        win.configure(width=1350, height=810)
        screen.sync()
        x11.wait_for((host / "connected").exists, "no connection")
        time.sleep(1)
        x11.key("Escape")
        x11.key("0", "Alt_L")
        ask(1, "check")
        x11.key("d")
        time.sleep(3)
        shot("command-review")
        details = read_tab()
        assert "SSH · dev" in details and str(project) in details and "wc -l README.txt" in details
        assert not model.results
        focus_agent()
        decide("Return", 1)
        assert model.results[0].startswith("exit code 0\n") and str(project) in model.results[0], model.results
        win.configure(width=900, height=594)
        screen.sync()
        ask(2, "create")
        x11.key("d")
        time.sleep(.4)
        focus_agent()
        shot("command-narrow")
        decide("Escape", 2)
        assert "rejected" in model.results[1] and not (project / "skipped.txt").exists()
        win.configure(width=1350, height=810)
        screen.sync()
        ask(3, "status")
        decide("Return", 3)
        assert model.results[2].startswith("exit code 7"), model.results
        command("agent log")
        shot("command-history")
        history = read_tab()
        assert history.index("退出码 7") < history.index("已拒绝") < history.index("退出码 0")
        assert history.count(str(project)) == 3 and "timeout_secs" not in history
        assert "wc -l README.txt" in history and "touch skipped.txt" in history
        assert model.count == 3
        print("SSH command details, actual working directory, reject, exit 7 and action log passed")
    except Exception:
        if app.poll() is None:
            shot("failure")
        raise
    finally:
        if app.poll() is None:
            app.terminate()
            app.wait(timeout=6)
        screen.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, HTTPServer(("127.0.0.1", 0), Provider) as model:
        model.count, model.results = 0, []
        Thread(target=model.serve_forever, daemon=True).start()
        try:
            verify(str(Path(sys.argv[1]).resolve()), Path(tmp), Path(sys.argv[2]), model)
        finally:
            model.shutdown()
