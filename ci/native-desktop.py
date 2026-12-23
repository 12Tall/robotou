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
    # A detached server can inherit the workspace as its current directory.
    # Own its lifetime so Windows releases all directory handles before cleanup.
    def server(action):
        return [exe, "server", action, "--dir", root / "srv"]

    service = subprocess.Popen(server("run"), env=env)
    try:
        deadline = time.monotonic() + 20
        while service.poll() is None and time.monotonic() < deadline:
            if subprocess.run(server("status"), env=env, capture_output=True, timeout=5).returncode == 0:
                break
            time.sleep(.2)
        else:
            raise RuntimeError("test server did not become ready")
        try:
            present(exe, env, profile, project, integrated)
        finally:
            subprocess.run(server("stop"), env=env, check=True, timeout=15)
            if service.wait(timeout=15) != 0:
                raise RuntimeError("test server failed to shut down")
    finally:
        if service.poll() is None:
            service.terminate()
            service.wait(timeout=10)


def present(exe, env, profile, project, integrated):
    log = profile / "data/logs/robotou.log"
    app = subprocess.Popen([exe, "--fresh", project], env=env)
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


if __name__ == "__main__":
    for integrated in (True, False):
        folder = tempfile.TemporaryDirectory(prefix="rt-")
        try:
            check(Path(sys.argv[1]).resolve(), Path(folder.name), integrated)
        finally:
            # ConPTY shell teardown can lag behind the server exit.
            deadline = time.monotonic() + 10
            while True:
                try:
                    folder.cleanup()
                    break
                except PermissionError:
                    if os.name != "nt" or time.monotonic() >= deadline:
                        raise
                    time.sleep(.2)
