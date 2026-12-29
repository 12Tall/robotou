"""Check pre-desktop static entries and CLI behavior. UX is tested in desktop-linux.sh."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[3]
BASELINE = Path(__file__).with_name("desktop_before_20261222.json")


def inventory(root=ROOT):
    def source(path):
        return (root / path).read_text(encoding="utf-8")

    app = source("crates/robotou/src/app.rs")
    pane = source("crates/robotou-core/src/pane.rs").split("pub enum PaneKind {", 1)[1].split("\n}", 1)[0]
    menu = source("crates/robotou/src/menubar.rs")
    actions = menu.split("fn entries(", 1)[1].split("/// Every text", 1)[0]
    # A visibility check alone does not add an item to a menu.
    actions = re.sub(r'(?m)^\s*(?:if app\.command_visible|list\.retain\().*$', '', actions)
    return {
        "static command IDs": set(re.findall(r'CommandSpec::new\(\s*"([\w.]+)"', app)),
        "menu actions": set(re.findall(r'"([a-z]+\.[a-z_]+(?: [^"]*)?)"', actions)),
        "pane kinds": set(re.findall(r"^    (\w+)(?=,|\(| \{)", pane, re.M)),
    }


def compare(root=ROOT):
    current = inventory(root)
    # This worktree already contained unreleased features when GUI work began.
    baseline = json.loads(BASELINE.read_text(encoding="utf-8"))["inventory"]
    if current.keys() != baseline.keys():
        raise AssertionError("inventory categories differ from the pre-desktop snapshot")
    for kind, names in baseline.items():
        expected = set(names)
        if kind == "static command IDs":
            # The file panel now starts at its workspace root on every platform.
            expected.discard("workspace.parent")
            if "workspace.parent" in current[kind]:
                raise AssertionError("obsolete parent action registered")
        if kind == "menu actions":
            # Saved-session actions moved into the workspace picker. Check their
            # compatibility commands as well as the shared menu entry.
            moved = {"session.new_prompt", "session.save_prompt", "session.rename_prompt",
                     "session.delete_prompt", "workspace.prune", "session.manage"}
            assert "workspace.pick" in current[kind]
            app = (root / "crates/robotou/src/app.rs").read_text(encoding="utf-8")
            assert all(f'"{name}"' in app for name in moved)
            assert "self.open_session_manager(id)" in app
            expected -= moved
            expected -= {"session.running", "sessions.host", "sessions.host_new",
                         "sessions.devices"}
        missing = expected - current[kind]
        if not expected or missing:
            raise AssertionError((kind, sorted(missing)))
        print(kind, len(expected), "retained,", len(current[kind]) - len(expected), "added")


def headless(executable, home):
    env = dict(os.environ, HOME=home, ROBOTOU_HOME=home, XDG_CONFIG_HOME=home,
               XDG_RUNTIME_DIR=home, ROBOTOU_SINGLE_INSTANCE="0", LC_ALL="C.UTF-8")
    for name in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "ROBOTOU_SERVER_DIR"):
        env.pop(name, None)

    def run(display, *args):
        return subprocess.run([executable, *args], env=dict(env, ROBOTOU_DISPLAY=display),
                              cwd=home, stdin=subprocess.DEVNULL, capture_output=True, timeout=30)

    for args in [("--help",), ("--version",), ("session", "list"), ("completions", "bash"),
                 ("server", "--invalid-command"), ("__complete", "0", "--", "--ver")]:
        terminal = run("tui", *args)
        desktop = run("gui", *args)
        expected = 1 if args[0] == "server" else 0
        assert terminal.returncode == desktop.returncode == expected, args
        assert terminal.stdout == desktop.stdout and terminal.stderr == desktop.stderr, args
        print("CLI", args[0], "passed")
    result = run("gui", "--fresh")
    assert result.returncode != 0 and result.stderr and b"panicked" not in result.stderr, result
    print("forced GUI without a display failed cleanly")


if __name__ == "__main__":
    compare()
    with tempfile.TemporaryDirectory() as directory:
        headless(str(Path(sys.argv[1]).resolve()), directory)
