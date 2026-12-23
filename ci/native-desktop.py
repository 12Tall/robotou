"""Smoke-test a packaged native GUI in a disposable workspace."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def check(exe, root, integrated):
    profile = root / "profile"
    project = root / "project"
    project.mkdir()
    (profile / "config").mkdir(parents=True)
    (profile / "config/config.toml").write_text(
        f"[desktop]\nintegrated_titlebar = {str(integrated).lower()}\n"
        "tray = false\ncalendar_wallpaper = false\n[vault]\nremember = false\n"
        "[update]\ncheck = false\nauto = false\n", encoding="utf8")
    env = dict(os.environ, ROBOTOU_HOME=str(profile), ROBOTOU_SERVER_DIR=str(root / "srv"),
               ROBOTOU_DISPLAY="gui", ROBOTOU_SINGLE_INSTANCE="0")
    log = profile / "data/logs/robotou.log"
    app = subprocess.Popen([exe, "--fresh", project], env=env, cwd=project)
    try:
        deadline = time.monotonic() + 45
        while time.monotonic() < deadline:
            if app.poll() is not None:
                raise RuntimeError(f"GUI exited before first frame ({app.returncode})")
            if log.exists() and "desktop frame presented" in log.read_text(encoding="utf8"):
                time.sleep(1)
                if app.poll() is not None:
                    raise RuntimeError("GUI exited immediately after first frame")
                print(f"Native window presented, integrated_titlebar={integrated}")
                return
            time.sleep(.2)
        raise RuntimeError("no desktop frame presented")
    finally:
        if app.poll() is None:
            app.terminate()
            app.wait(timeout=10)
        subprocess.run([exe, "server", "stop", "--dir", root / "srv"], env=env,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=15)


if __name__ == "__main__":
    for integrated in (True, False):
        with tempfile.TemporaryDirectory(prefix="rt-") as tmp:
            check(Path(sys.argv[1]).resolve(), Path(tmp), integrated)
