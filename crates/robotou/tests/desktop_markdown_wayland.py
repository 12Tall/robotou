"""Exercise the native Wayland editor with Xwayland disabled."""
from collections import Counter
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from PIL import Image
from desktop_calendar_wayland import headless_sway, wait_for


def verify(exe, home):
    with headless_sway(home, "") as (env, root):
        env.update(ROBOTOU_DISPLAY="gui", ROBOTOU_SINGLE_INSTANCE="0", GDK_BACKEND="wayland")
        (home / "config").mkdir(exist_ok=True)
        (home / "config/config.toml").write_text('[desktop]\ntray=false\ncalendar_wallpaper=false\n')
        path = root / "demo.md"
        path.write_text("Original\n\n![test](plot.png)\n")
        Image.new("RGB", (180, 90), "#ad2277").save(root / "plot.png")

        def run(*cmd):
            return subprocess.check_output(cmd, env=env, timeout=5)

        def visible():
            assert app.poll() is None, "workspace exited"
            frame = Image.open(io.BytesIO(run("grim", "-"))).convert("RGB")
            return sum(count for count, rgb in frame.getcolors(1 << 22) if rgb == (173,34,119)) > 1000

        def keys(*args):
            run("wtype", "-s", "200", "-d", "60", *args, "-s", "250")
            time.sleep(.25)

        run("swaymsg", "-q", "output", "HEADLESS-1", "scale", "1")
        app = subprocess.Popen([exe, "--fresh", str(root)], env=env)
        try:
            wait_for(lambda: b'robotou' in run("swaymsg", "-t", "get_tree").lower(), "workspace missing")
            time.sleep(2)
            keys("-k", "Return")
            keys("-M", "alt", "-k", "a", "-m", "alt")
            keys("file preview_rich demo.md")
            keys("-k", "Return")
            wait_for(visible, "no preview image")
            keys("v")
            time.sleep(2)
            wait_for(visible, "no inline image")
            keys("q")
            assert "q" not in path.read_text()
            keys("-M", "alt", "-k", "t", "-m", "alt")
            wait_for(lambda: not visible(), "inactive editor still visible")
            keys("-M", "alt", "-k", "Left", "-m", "alt")
            wait_for(visible, "return lost the draft")
            keys("-M", "ctrl", "-k", "s", "-m", "ctrl")
            wait_for(lambda: "q" in path.read_text(), "save did not reach original buffer")
            assert "Original" in path.read_text() and "plot.png" in path.read_text()
            keys("-k", "Escape")
            wait_for(lambda: not visible(), "editor did not close")
            proc = Path(f"/proc/{app.pid}")
            def sample():
                threads = Counter()
                for task in (proc / "task").iterdir():
                    try:
                        threads[(task / "comm").read_text().strip()] += 1
                    except (FileNotFoundError, ProcessLookupError):
                        continue
                data = (proc / "status").read_text().splitlines()
                rss = int(next(line for line in data if line.startswith("VmRSS:")).split()[1])
                return rss, len(list((proc / "fd").iterdir())), sum(threads.values()), threads

            samples = []
            for turn in range(int(os.environ.get("ROBOTOU_MD_STRESS", "0"))):
                keys("-M", "alt", "-k", "a", "-m", "alt")
                keys("file edit_markdown demo.md", "-k", "Return")
                wait_for(visible, "editor did not reopen")
                keys("-k", "Escape")
                wait_for(lambda: not visible(), "editor did not close")
                samples.append(sample())
                print("cycle", turn + 1, "RSS KiB, FDs, threads", samples[-1][:3], flush=True)
            if len(samples) >= 10:
                # Check resources again after asynchronous WebKit teardown.
                print("new threads", samples[-1][3] - samples[4][3], flush=True)
                time.sleep(5)
                idle = sample()
                print("idle", idle[:3], "new threads", idle[3] - samples[4][3], flush=True)
                assert all(a <= b + limit for a, b, limit in
                           zip(idle[:3], samples[4][:3], (32768, 4, 4))), idle[:3]
            print("Wayland inline edit, tab restoration, save and close passed")
        finally:
            if len(sys.argv) > 2 and app.poll() is None:
                Path(sys.argv[2]).write_bytes(run("grim", "-"))
            app.terminate()
            app.wait(timeout=6)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        verify(str(Path(sys.argv[1]).resolve()), Path(tmp))
