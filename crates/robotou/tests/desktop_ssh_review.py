"""Exercise Agent review against a local robotou server over the fake SSH fixture."""
from http.server import HTTPServer
from pathlib import Path
import subprocess
import sys
import tempfile
from threading import Thread
import time

from PIL import ImageGrab
import desktop_ssh_ipv6 as ssh
import desktop_tray as x11
from desktop_review import Provider, SOURCE, OLD, NEW


def verify(binary, home, output, provider):
    host, client, env = ssh.fixture(binary, home)
    root = host / "northstar"
    target = root / "main.rs"
    original = SOURCE.replace(OLD, NEW)
    target.write_text(original)
    output.mkdir(parents=True, exist_ok=True)
    with (client / "config/config.toml").open("a") as config:
        config.write('[agent]\nprovider="local"\n[providers.local]\nkind="openai"\n'
                     f'base_url="http://127.0.0.1:{provider.server_port}/v1"\n'
                     'model="ssh-review"\napi_key_env=""\n')
    screen = x11.screen = x11.display.Display()
    app = subprocess.Popen([binary, "--fresh", "dev:~/northstar"], cwd=client, env=env)

    def shot(name):
        time.sleep(.35)
        assert app.poll() is None
        size = win.get_geometry()
        ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(0, 0, size.width, size.height)).save(output / f"{name}.png")

    def diff():
        area = ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(995, 100, 1350, 740))
        colors = {rgb: n for n, rgb in area.getcolors(1 << 20)}
        # A single file preview can arrive before the other SSH reads.
        # Wait for the cyan selection row of the actual batch before marking.
        return (colors.get((114, 204, 220), 0) > 4000 and
                min(colors.get(rgb, 0) for rgb in ((20, 50, 43), (60, 33, 42))) > 400)

    try:
        win = x11.window()
        win.configure(width=1350, height=810)
        screen.sync()
        x11.wait_for((host / "connected").exists, "no connection")
        time.sleep(1)
        x11.key("Escape")
        x11.key("0", "Alt_L")
        for key in "batch":
            x11.key(key)
        x11.key("Return")
        x11.wait_for(lambda: provider.proposals == 4 and diff(), "SSH diff missing")
        time.sleep(.5)
        x11.key("space")
        x11.key("Up")
        x11.key("space")
        x11.key("Down")
        x11.key("d")
        time.sleep(.4)
        center = ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(250, 40, 970, 420))
        colors = center.getcolors(1 << 20)
        assert sum(n for n, (r, g, b) in colors if r > 175 and r - max(g, b) > 50) > 20
        assert sum(n for n, (r, g, b) in colors if g > 160 and g - r > 50 and g - b > 12) > 40
        # Wait for the connection notices to leave the top of the workspace.
        def notices_gone():
            strip = ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(800, 38, 1330, 88))
            return sum(n for n, (r, g, b) in strip.getcolors(1 << 20)
                       if g > 165 and b > 165 and r < 145) < 5000

        x11.wait_for(notices_gone, "connection notices did not clear")
        shot("ssh-review")
        assert not provider.results and target.read_text() == original
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=1150, y=600)
        for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
            x11.xtest.fake_input(screen, event, 1)
        screen.sync()
        x11.key("Return")
        win.configure(width=900, height=594)
        screen.sync()
        shot("ssh-confirm")
        # Change the host in the interval between the first and second reads.
        target.write_text(original.replace("limit = 24", "limit = 25"))
        x11.key("s", "Control_L")
        x11.wait_for(lambda: len(provider.results) == 1, "no results")
        assert [key for key, _ in provider.batch] == ["batch-0", "batch-1", "batch-2"]
        assert not provider.batch[0][1].startswith("edited "), provider.batch
        assert "rejected" in provider.batch[1][1]
        assert target.read_text() == original.replace("limit = 24", "limit = 25")
        assert not (root / "experimental.toml").exists()
        assert (root / "notes.md").read_text() == "# Preview\nBudget: 32\n"
        assert provider.proposals == 4
        win.configure(width=1350, height=810)
        screen.sync()
        time.sleep(.5)
        x11.key("Escape")
        x11.wait_for(notices_gone, "save notifications did not clear")
        shot("ssh-result")
        # A second round edits existing files. Only the user drives history.
        from desktop_connections import command
        budget = root / "budget.txt"
        limits = root / "limits.txt"
        budget.write_text("Preview: 32\n")
        limits.write_text("Limit: 32\n")
        provider.revisions = [("budget.txt", "Preview: 32", "Preview: 48"),
                              ("limits.txt", "Limit: 32", "Limit: 48")]
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=1150, y=740)
        for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
            x11.xtest.fake_input(screen, event, 1)
        screen.sync()
        for key in "revise":
            x11.key(key)
        x11.key("Return")
        x11.wait_for(lambda: provider.proposals == 5 and diff(), "SSH edits missing")

        def confirm_pair():
            x11.key("space")
            x11.key("Down")
            x11.key("space")
            x11.key("Return")
            x11.key("s", "Control_L")

        confirm_pair()
        x11.wait_for(lambda: len(provider.results) == 2, "no SSH edits")
        assert budget.read_text() == "Preview: 48\n" and limits.read_text() == "Limit: 48\n"
        time.sleep(.6)
        command("agent history")
        shot("ssh-undo")
        confirm_pair()
        x11.wait_for(lambda: budget.read_text() == "Preview: 32\n" and limits.read_text() == "Limit: 32\n",
                     "SSH undo did not reach host")
        time.sleep(.6)
        command("agent history")
        x11.wait_for(notices_gone, "undo notifications did not clear")
        shot("ssh-redo")
        limits.write_text("Manual edit\n")
        confirm_pair()
        x11.wait_for(lambda: budget.read_text() == "Preview: 48\n", "SSH redo missing")
        time.sleep(.6)
        assert limits.read_text() == "Manual edit\n"
        assert provider.proposals == 5 and len(provider.results) == 2
        x11.wait_for(notices_gone, "redo notifications did not clear")
        shot("ssh-history-result")
        print("SSH review, conflict, skipped file, create, undo and independent redo passed")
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
        model.results = []
        # The fourth scripted response in the shared fixture proposes three files.
        model.proposals = 3
        Thread(target=model.serve_forever, daemon=True).start()
        try:
            verify(str(Path(sys.argv[1]).resolve()), Path(tmp), Path(sys.argv[2]), model)
        finally:
            model.shutdown()
