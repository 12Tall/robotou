"""Exercise the editor with a virtual keyboard, no Xwayland and an external clipboard."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile

from desktop_calendar_wayland import headless_sway, wait_for


def verify(executable, home):
    with headless_sway(home, "") as (env, sample):
        (home / "config").mkdir()
        (home / "config/config.toml").write_text("[desktop]\ntray=false\ncalendar_wallpaper=false\n")
        note = sample / "notes.txt"
        note.write_text("tail")
        content = "剪贴板 · Wayland\n第二行 "
        app = subprocess.Popen([executable, "--fresh", str(sample)], env=env)

        def run(*args, **kwargs):
            assert app.poll() is None, "workspace exited"
            return subprocess.check_output(args, env=env, text=True, timeout=5, **kwargs)

        def focused():
            def matches(node):
                if node.get("focused") and node.get("app_id") == "robotou":
                    return True
                return any(matches(child) for child in node.get("nodes", []))
            return matches(json.loads(run("swaymsg", "-t", "get_tree")))

        try:
            wait_for(focused, "Wayland app_id missing or workspace not focused")
            run("wl-copy", "--", content, stderr=subprocess.DEVNULL)
            run("wtype", "-s", "400", "-k", "Escape", "-s", "300",
                "-M", "alt", "-k", "n", "-m", "alt", "-s", "300", "notes",
                "-s", "600", "-k", "Return", "-s", "500",
                "-M", "ctrl", "-M", "shift", "-k", "v", "-m", "shift",
                "-s", "300", "-k", "s", "-m", "ctrl")
            wait_for(lambda: note.read_text() == content + "tail", "external paste/save failed")
            run("wtype", "-s", "250", "-M", "ctrl", "-k", "a", "-s", "200",
                "-k", "c", "-m", "ctrl")
            wait_for(lambda: run("wl-paste", "-n") == note.read_text(), "copy to Wayland failed")
            print("native app_id and multilingual clipboard passed", flush=True)
        finally:
            app.terminate()
            app.wait(timeout=5)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temporary:
        verify(str(Path(sys.argv[1]).resolve()), Path(temporary))
