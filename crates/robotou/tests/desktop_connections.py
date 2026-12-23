"""X11 connection center and isolated SSH workspace routing. No network access."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from PIL import ImageGrab

import desktop_tray as x11
from desktop_ssh_ipv6 import fixture
from desktop_workspace import type_text


def command(text):
    x11.key("a", "Alt_L")
    time.sleep(.18)
    type_text(text)
    x11.key("Return")
    time.sleep(.55)


def verify(exe, root, out):
    server, client, env = fixture(exe, root)
    out.mkdir(parents=True, exist_ok=True)
    route = client / "data/ssh-routes-v1"
    route.mkdir(parents=True, exist_ok=True)
    policy = route / "workspaces.json"
    global_policy = route / "interfaces.json"
    logs = server / "attempts"
    ssh = server / "bin/ssh"
    # The server fixture stays offline. Assert the interface list actually
    # passed to ssh, and emulate its fd helper's lease for the UI.
    ssh.write_text(ssh.read_text().replace('export HOME="$FIXTURE"', '''/usr/bin/python3 - <<'END'
import json, os, pathlib
req = json.loads(os.environ.get('ROBOTOU_SSH_ROUTE_V1', '{}'))
with (pathlib.Path(os.environ['FIXTURE'])/'attempts').open('a') as f:
    print(json.dumps(req.get('names')), file=f)
if req.get('lease'):
    pathlib.Path(req['lease']).write_text(req['names'][0])
END
export HOME="$FIXTURE"'''))
    nics = sorted(d.name for d in Path('/sys/class/net').iterdir() if d.name != 'lo')
    assert nics
    global_policy.write_text(json.dumps([nics[-1]]))
    x11.screen = x11.display.Display()
    app = subprocess.Popen([exe, "--fresh", "dev:~/northstar"], cwd=client, env=env)
    try:
        win = x11.window()

        def resize(width, height):
            win.configure(width=width, height=height)
            x11.screen.sync()
            time.sleep(.4)

        def shot(name):
            time.sleep(.45)
            geo = win.get_geometry()
            # Exclude the host-specific bottom status rows from documentation captures.
            ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(0, 0, geo.width, geo.height - 72)).save(out/f"{name}.png")
            assert app.poll() is None

        resize(1152, 648)
        x11.wait_for((server/"connected").exists, "first login")
        time.sleep(1)
        x11.key("Escape")
        assert json.loads(logs.read_text().splitlines()[-1]) == [nics[-1]]
        command("session connections")
        shot("overview")
        x11.key("a")
        shot("addresses")
        x11.key("e")
        x11.key("space")
        shot("edit")
        x11.key("Escape")
        assert not policy.exists()
        x11.key("e")
        x11.key("space")
        x11.key("s", "Control_L")
        x11.key("Escape")
        shot("saved")
        assert policy.exists() and json.loads(policy.read_text())[0]["names"] == nics[:1]
        ids = json.loads(policy.read_text())[0]["ids"]
        for path in ["~/northstar", str(server / "northstar")]:
            assert hashlib.sha256(f"dev\0{path}".encode()).hexdigest() in ids
        assert len(logs.read_text().splitlines()) == 1
        x11.key("r")
        shot("confirm")
        x11.key("Escape")
        assert len(logs.read_text().splitlines()) == 1
        command("ssh reconnect")
        x11.key("y")
        time.sleep(1.5)
        shot("reconnected")
        assert [json.loads(s) for s in logs.read_text().splitlines()] == [[nics[-1]],nics[:1]]
        command("session new studio")
        # The plugin toolbar can shift the tab strip down by a row.
        def selected_tab(left):
            row = ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(left, 18, left+320, 90))
            return sum(n for n, color in row.getcolors(65536) if color == (40, 73, 95)) > 2000

        def click(x,y):
            x11.xtest.fake_input(x11.screen, x11.X.MotionNotify, x=x, y=y)
            for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
                x11.xtest.fake_input(x11.screen, event, 1)
            x11.screen.sync()
            time.sleep(.2)

        x11.wait_for(lambda: selected_tab(700), "second session did not become active")
        time.sleep(.5)
        x11.key("Escape")
        command("session connections")
        click(200,297)
        shot("sessions")
        resize(540, 396)
        shot("compact")
        click(182,275)
        x11.key("e")
        shot("compact-edit")
        x11.key("space")
        x11.key("s","Control_L")
        time.sleep(.45)
        assert json.loads(policy.read_text()) == []
        assert json.loads(global_policy.read_text()) == [nics[-1]]
        x11.key("Escape")
        x11.key("Return")
        resize(1152, 648)
        x11.wait_for(lambda: selected_tab(150), "switch did not activate original SSH session")
        shot("switched")
        # Retain the first connection while a second SSH workspace inherits
        # the default. The earlier policy reset must not migrate live sessions.
        (server / "atlas").mkdir()
        command("session new builder")
        x11.wait_for(lambda: selected_tab(800), "third session did not become active")
        time.sleep(.65)
        x11.key("Escape")
        command("remote open build atlas")
        time.sleep(2)
        shot("builder")
        assert json.loads(logs.read_text().splitlines()[-1]) == [nics[-1]]
        command("session connections")
        shot("multi")
        x11.key("a")
        x11.key("e")
        shot("multi-edit")
        x11.key("Escape")
        x11.key("Escape")
        print("PASS isolated SSH defaults, per-workspace overrides, cancel, confirmed redial and inherit",flush=True)
    finally:
        if app.poll() is None:
            app.terminate()
            app.wait(timeout=6)
        x11.screen.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        verify(str(Path(sys.argv[1]).resolve()), Path(root), Path(sys.argv[2]))
