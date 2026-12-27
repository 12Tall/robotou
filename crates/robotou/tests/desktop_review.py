"""Run a real local file review against an isolated, deterministic streaming provider."""
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from threading import Thread
import time

from PIL import ImageGrab

import desktop_tray as x11
from desktop_connections import command


OLD = '    let limit = 10;'
NEW = '    // Respect the preview budget.\n    let limit = 24;'
SOURCE = 'fn main() {\n' + OLD + '\n    println!("{limit}");\n}\n'


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        assert self.path == "/v1/chat/completions"
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        last = data["messages"][-1]
        if last["role"] == "tool":
            if self.server.proposals == 4:
                self.server.batch = [(m["tool_call_id"], m["content"])
                                     for m in data["messages"][-3:]]
            self.server.results.append(last["content"])
            delta = {"content": "Review finished."}
            reason = "stop"
        else:
            self.server.proposals += 1
            delta = {"tool_calls": [{
                "index": 0, "id": f"edit-{self.server.proposals}", "type": "function",
                "function": {"name": "edit_file", "arguments": json.dumps({
                    "path": "main.rs", "old_text": OLD, "new_text": NEW,
                })},
            }]}
            if self.server.proposals == 4:
                changes = [
                    ("edit_file", {"path": "main.rs", "old_text": "limit = 24", "new_text": "limit = 32"}),
                    ("write_file", {"path": "experimental.toml", "content": "experimental = true\n"}),
                    ("write_file", {"path": "notes.md", "content": "# Preview\nBudget: 32\n"}),
                ]
                delta = {"tool_calls": [
                    {"index": i, "id": f"batch-{i}", "type": "function",
                     "function": {"name": name, "arguments": json.dumps(args)}}
                    for i, (name, args) in enumerate(changes)
                ]}
            if self.server.proposals == 5:
                delta = {"tool_calls": [
                    {"index": i, "id": f"revision-{i}", "type": "function",
                     "function": {"name": "edit_file", "arguments": json.dumps({
                         "path": path, "old_text": old, "new_text": new})}}
                    for i, (path, old, new) in enumerate(getattr(self.server, "revisions", [
                        ("budget.txt", "Preview: 32", "Preview: 48"),
                        ("main.rs", "limit = 32", "limit = 48"),
                    ]))
                ]}
            reason = "tool_calls"
        event = {"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
        payload = ("data: " + json.dumps(event) + "\n\ndata: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


def verify(binary, home, server, output):
    project = home / "northstar"
    project.mkdir()
    path = project / "main.rs"
    path.write_text(SOURCE)
    config = home / "config"
    config.mkdir()
    (config / "config.toml").write_text(
        '[ui]\nlanguage="zh-CN"\n[desktop]\ntray=false\ncalendar_wallpaper=false\n'
        '[agent]\nprovider="local"\n[providers.local]\nkind="openai"\n'
        f'base_url="http://127.0.0.1:{server.server_port}/v1"\n'
        'model="local-review"\napi_key_env=""\n')
    env = {k: os.environ[k] for k in ("PATH", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                      "LD_LIBRARY_PATH", "XDG_RUNTIME_DIR") if k in os.environ}
    env.update(HOME=str(home), ROBOTOU_HOME=str(home), XDG_CONFIG_HOME=str(config),
               SHELL="/bin/bash", LANG="C.UTF-8", GIT_CONFIG_NOSYSTEM="1",
               ROBOTOU_DISPLAY="gui", ROBOTOU_SINGLE_INSTANCE="0", WINIT_X11_SCALE_FACTOR="1")

    def git(*args):
        return subprocess.check_output(["git", *args], cwd=project, env=env)

    git("init", "-q", "-b", "main")
    git("add", "main.rs")
    screen = x11.screen = x11.display.Display()
    app = subprocess.Popen([binary, "--fresh", str(project)], env=env)

    def snapshot(name):
        assert app.poll() is None
        if output:
            output.mkdir(parents=True, exist_ok=True)
            geometry = win.get_geometry()
            ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(
                0, 0, geometry.width // 9 * 9, geometry.height // 18 * 18
            )).save(output / (name + ".png"))

    def click(x, y):
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=x, y=y)
        for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
            x11.xtest.fake_input(screen, event, 1)
        screen.sync()
        time.sleep(.1)

    def approval_button():
        # Locate the green button below the two diff backgrounds, in Agent.
        image = ImageGrab.grab(xdisplay=env["DISPLAY"])
        x0 = win.get_geometry().width - 360
        strip = image.crop((x0, 72, x0 + 360, win.get_geometry().height - 80))
        colors = dict((rgb, n) for n, rgb in strip.getcolors(1 << 20))
        if not all(colors.get(rgb, 0) > 400 for rgb in ((20, 50, 43), (60, 33, 42))):
            return None
        for y in range(strip.height - 1, 0, -1):
            for x in range(strip.width):
                r, g, b = strip.getpixel((x, y))
                if g > 150 and g - r > 40 and g - b > 25:
                    return x0 + x, y + 72
        return None

    def ask(number):
        for key in "adjust":
            x11.key(key)
        x11.key("Return")
        x11.wait_for(lambda: server.proposals == number and approval_button(),
                     "missing file review with additions and deletions")
        snapshot(f"review-{number}")
        assert server.proposals == number and len(server.results) == number - 1

    def settled(number):
        x11.wait_for(lambda: len(server.results) == number, "tool answer missing")
        time.sleep(.6)

    def diff_visible():
        # The read-only diff has red deletions and green additions in the editor.
        image = ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(270, 60, 920, 280))
        colors = image.getcolors(1 << 20)
        return (sum(n for n, (r, g, b) in colors if r > 175 and r - max(g, b) > 50) > 20
                and sum(n for n, (r, g, b) in colors if g > 160 and g - r > 50 and g - b > 12) > 50)

    def draft_button():
        # The remove button only appears after a quote is attached.
        area = ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(990, 660, 1348, 745))
        points = [(990 + i % area.width, 660 + i // area.width)
                  for i, (r, g, b) in enumerate(area.getdata())
                  if r > 145 and r > g + 45 and r > b + 25]
        return points[len(points) // 2] if points else None

    try:
        win = x11.window()
        win.configure(width=1350, height=810)
        screen.sync()
        time.sleep(.25)
        x11.key("Escape")
        click(75, 80)
        click(75, 80)
        time.sleep(.4)
        x11.key("9", "Alt_L")
        time.sleep(.35)
        x11.key("Right", "Alt_L")
        x11.key("0", "Alt_L")
        # A global chat edits files only after a workspace session is chosen.
        command("agent workspace")
        time.sleep(.4)
        # The first two choices stay on this machine; the open session follows them.
        x11.key("Down")
        x11.key("Down")
        snapshot("workspace-choice")
        x11.key("Return")
        time.sleep(.6)
        ask(1)
        assert path.read_text() == SOURCE and not git("diff")
        win.configure(width=900, height=594)
        screen.sync()
        time.sleep(.6)
        assert approval_button(), "approval actions lost in narrow window"
        snapshot("compact")
        x11.key("Escape")
        settled(1)
        assert "rejected" in server.results[0]
        assert path.read_text() == SOURCE and not git("diff")
        snapshot("reject")
        win.configure(width=1350, height=810)
        screen.sync()
        time.sleep(.4)
        ask(2)
        path.write_text(SOURCE + "// manual change\n")
        x11.key("Return")
        settled(2)
        assert path.read_text() == SOURCE + "// manual change\n"
        assert not server.results[1].startswith("edited ")
        snapshot("stale")
        time.sleep(.8)
        ask(3)
        click(*approval_button())
        settled(3)
        assert path.read_text() == SOURCE.replace(OLD, NEW) + "// manual change\n"
        assert b"+    let limit = 24;" in git("diff")
        assert server.proposals == 3 and len(server.results) == 3
        assert not diff_visible()
        snapshot("applied")
        click(78, 620)
        click(78, 620)
        x11.wait_for(diff_visible, "Git changes did not open a diff")
        snapshot("diff")
        before = git("diff")
        assert not draft_button()
        x11.key("a")
        button = x11.wait_for(draft_button, "missing diff reference")
        snapshot("diff-draft")
        click(*button)
        x11.wait_for(lambda: not draft_button(), "diff reference was not removed")
        assert server.proposals == 3 and len(server.results) == 3
        assert git("diff") == before
        print("Agent review, reject, stale approval, retry and Git diff draft passed", flush=True)
        for key in "batch":
            x11.key(key)
        x11.key("Return")
        x11.wait_for(lambda: server.proposals == 4 and approval_button(), "batch preview missing")
        # The green button below the diff marks one file without writing it.
        click(*approval_button())
        x11.key("Down")
        x11.key("space")
        x11.key("z", "Control_L")
        x11.key("Down")
        x11.key("space")
        x11.key("Down")
        time.sleep(.3)
        snapshot("batch")
        # Review sits one cell row below Toggle. A double-click must not
        # confirm, or return to the first stage via the newly placed Back.
        x, y = approval_button()
        click(x, y + 18)
        click(x, y + 18)
        time.sleep(.3)
        assert not approval_button(), "double-click did not stay on confirmation"
        assert git("diff") == before and len(server.results) == 3
        x11.key("Escape")
        x11.wait_for(approval_button, "Esc did not return to the batch")
        win.configure(width=900, height=594)
        screen.sync()
        time.sleep(.5)
        snapshot("batch-compact")
        x11.key("Return")
        x11.key("Return")
        time.sleep(.3)
        snapshot("batch-confirm")
        assert git("diff") == before and len(server.results) == 3
        assert not (project / "notes.md").exists()
        x11.key("Escape")
        x11.key("Return")
        x11.key("s", "Control_L")
        settled(4)
        assert [key for key, _ in server.batch] == ["batch-0", "batch-1", "batch-2"]
        assert "rejected" in server.batch[1][1]
        assert "limit = 32" in path.read_text() and "// manual change" in path.read_text()
        assert not (project / "experimental.toml").exists()
        assert (project / "notes.md").read_text() == "# Preview\nBudget: 32\n"
        assert server.proposals == 4 and len(server.results) == 4
        # Defer the optional Markdown language server prompt in this fresh profile.
        x11.key("Escape")
        win.configure(width=1350, height=810)
        screen.sync()
        time.sleep(.5)
        snapshot("batch-applied")
        print("Batch selection, undo, confirmation and independent results passed", flush=True)

        budget = project / "budget.txt"
        budget.write_text("Preview: 32\n")
        original = path.read_text()
        click(1150, 740)
        for key in "revise":
            x11.key(key)
        x11.key("Return")
        x11.wait_for(lambda: server.proposals == 5 and approval_button(), "revision missing")
        x11.key("space")
        x11.key("Down")
        x11.key("space")
        x11.key("Return")
        x11.key("s", "Control_L")
        settled(5)
        updated = original.replace("limit = 32", "limit = 48")
        assert path.read_text() == updated and budget.read_text() == "Preview: 48\n"

        def select_pair():
            command("agent history")
            click(*x11.wait_for(approval_button, "history diff missing"))
            x11.key("Down")
            x11.key("space")
            x11.key("Up")
            time.sleep(.3)

        select_pair()
        x11.key("d")
        time.sleep(.6)
        snapshot("history")
        click(1150, 600)
        win.configure(width=900, height=594)
        screen.sync()
        time.sleep(.4)
        x11.key("Return")
        time.sleep(.3)
        snapshot("history-confirm")
        x11.key("Escape")
        x11.key("Escape")
        assert path.read_text() == updated and budget.read_text() == "Preview: 48\n"
        win.configure(width=1350, height=810)
        screen.sync()
        time.sleep(.3)
        select_pair()
        x11.key("Return")
        x11.key("s", "Control_L")
        x11.wait_for(lambda: path.read_text() == original and budget.read_text() == "Preview: 32\n",
                     "undo did not restore both files")
        select_pair()
        snapshot("history-redo")
        x11.key("Return")
        budget.write_text("Manual edit\n")
        x11.key("s", "Control_L")
        x11.wait_for(lambda: path.read_text() == updated, "redo of independent file failed")
        time.sleep(.6)
        assert budget.read_text() == "Manual edit\n"
        assert (project / "notes.md").read_text() == "# Preview\nBudget: 32\n"
        assert server.proposals == 5 and len(server.results) == 5
        snapshot("history-result")
        print("History cancel, undo, redo, manual conflict and no new requests passed", flush=True)
    except Exception:
        if app.poll() is None:
            snapshot("failure")
        raise
    finally:
        app.terminate()
        app.wait(timeout=6)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory, HTTPServer(("127.0.0.1", 0), Provider) as server:
        server.results = []
        server.proposals = 0
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            verify(str(Path(sys.argv[1]).resolve()), Path(directory), server,
                   Path(sys.argv[2]) if len(sys.argv) > 2 else None)
        finally:
            server.shutdown()
