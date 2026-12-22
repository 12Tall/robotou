"""Exercise three launches with the actual workspace and an isolated fake SSH transport."""
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time

from PIL import ImageGrab
import desktop_tray as x11


SSH = r"""#!/bin/sh
set -eu
ipv6=no
for last; do
    case "$last" in
        -6) ipv6=yes ;;
        HostName=*) test "$last" = "HostName=2001:1234:5678::10" ;;
        -V) echo OpenSSH_9.5 >&2; exit 0 ;;
        -G) printf 'user lin\nhostname 192.0.2.10\nport 22\naddressfamily any\n'; exit 0 ;;
    esac
done
export HOME="$FIXTURE"
export PATH="$HOME/bin:/usr/bin:/bin"
if [ "$ipv6" = yes ]; then
    echo v6 >> "$HOME/routes"
    if [ -e "$HOME/down" ]; then
        echo 'ssh: connect to host dev port 22: Network is unreachable' >&2
        exit 255
    fi
    export SSH_CONNECTION='::1 2222 2001:1234:5678::10 22'
else
    echo original >> "$HOME/routes"
    export SSH_CONNECTION='192.0.2.11 2222 192.0.2.10 22'
fi
cd "$HOME"
exec env -i PATH="$PATH" HOME="$HOME" ROBOTOU_HOME="$HOME" SSH_CONNECTION="$SSH_CONNECTION" /bin/sh -c "$last"
"""


def fixture(executable, root):
    server = root / "host"
    client = root / "client"
    config = client / "config"
    project = server / "northstar"
    config.mkdir(parents=True)
    project.mkdir(parents=True)
    server.chmod(0o700)
    (project / "README.txt").write_text(
        "Northstar\n\n"
        "工作区连接检查\n\n"
        "- 打开项目目录，确认文件树已加载。\n"
        "- 在底部状态栏查看本次 SSH 连接使用的地址族。\n"
        "- 切换网络后重新打开项目，确认工作区路径保持不变。\n"
    )
    (project / "src").mkdir()
    (project / "docs").mkdir()
    (server / "bin").mkdir()
    launcher = server / "bin" / "robotou"
    launcher.write_text('#!/bin/sh\nif [ "$2" = stdio ]; then touch "$HOME/connected"; fi\nexec "$HOME/exe" "$@"\n')
    launcher.chmod(0o700)
    (server / "exe").symlink_to(executable)
    status = subprocess.run([executable, "server", "status"], env={"PATH": "/usr/bin:/bin", "HOME": str(server), "ROBOTOU_HOME": str(server)})
    assert status.returncode in (0, 3)
    for name, text in [("ssh", SSH), ("ip", "#!/bin/sh\necho '1: eth0 inet6 2001:1234:5678::10/64 scope global'\n")]:
        path = server / "bin" / name
        path.write_text(text)
        path.chmod(0o700)
    (config / "config.toml").write_text(
        '[ui]\nlanguage="zh-CN"\n[desktop]\ntray=false\ncalendar_wallpaper=false\n')
    env = {key: os.environ[key] for key in ("DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                            "XDG_RUNTIME_DIR", "LD_LIBRARY_PATH") if key in os.environ}
    env.update(HOME=str(client), ROBOTOU_HOME=str(client), ROBOTOU_DISPLAY="gui",
               ROBOTOU_SINGLE_INSTANCE="0", PATH=f"{server}/bin:/usr/bin:/bin", FIXTURE=str(server),
               SHELL="/bin/bash", LANG="C.UTF-8", WINIT_X11_SCALE_FACTOR="1")
    return server, client, env


def verify(executable, root, output):
    server, client, env = fixture(executable, root)
    x11.screen = x11.display.Display()
    routes = server / "routes"
    output.mkdir(exist_ok=True, parents=True)
    try:
        for name, expected in [("first", ["original"]), ("ipv6", ["v6"]), ("fallback", ["v6", "original"])]:
            routes.write_text("")
            connected = server / "connected"
            connected.unlink(missing_ok=True)
            if name == "fallback":
                (server / "down").touch()
            app = subprocess.Popen([executable, "--fresh", "dev:~/northstar"], cwd=client, env=env)
            try:
                win = x11.window()
                win.configure(width=1350, height=810)
                x11.screen.sync()
                x11.wait_for(lambda: len(routes.read_text().splitlines()) >= len(expected), "missing SSH login")
                x11.wait_for(connected.exists, "server stdio not launched")
                time.sleep(.8)
                x11.key("Escape")
                x11.xtest.fake_input(x11.screen, x11.X.MotionNotify, x=108, y=117)
                for _ in range(2):
                    for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
                        x11.xtest.fake_input(x11.screen, event, 1)
                    x11.screen.sync()
                    time.sleep(.08)
                time.sleep(5)
                assert app.poll() is None
                ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(0, 0, 1350, 810)).save(output / f"{name}.png")
                if name == "fallback":
                    def snapshot(tag):
                        time.sleep(.5)
                        ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(0, 0, 1350, 810)).save(output / f"{tag}.png")

                    def open_routes():
                        x11.xtest.fake_input(x11.screen, x11.X.MotionNotify, x=90, y=783)
                        for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
                            x11.xtest.fake_input(x11.screen, event, 1)
                        x11.screen.sync()
                        time.sleep(.2)
                        x11.key("Down")
                        x11.key("Down")
                        x11.key("Return")
                        time.sleep(.25)

                    x11.xtest.fake_input(x11.screen, x11.X.MotionNotify, x=90, y=783)
                    x11.screen.sync()
                    time.sleep(1)
                    snapshot("details")
                    policy = client / "data/ssh-routes-v1/interfaces.json"
                    open_routes()
                    snapshot("routes")
                    nics = sorted(p.name for p in Path("/sys/class/net").iterdir() if p.name != "lo")
                    if nics:
                        x11.key("space")
                        snapshot("manual")
                        x11.key("Escape")
                        assert not policy.exists(), "cancel saved an interface"
                        open_routes()
                        # 18 px rows at the fixture's fixed scale, above the apply row.
                        x11.xtest.fake_input(x11.screen, x11.X.MotionNotify, x=110, y=729 - 18 * len(nics))
                        for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
                            x11.xtest.fake_input(x11.screen, event, 1)
                        x11.screen.sync()
                        time.sleep(.3)
                        if len(nics) >= 2:
                            for _ in nics[1:]:
                                x11.key("Down")
                            x11.key("space")
                            snapshot("smart")
                        x11.key("s", "Control_L")
                        x11.wait_for(policy.is_file, "SSH route selection not saved")
                        selected = [nics[0], nics[-1]] if len(nics) >= 2 else nics
                        assert json.loads(policy.read_text()) == selected
                        open_routes()
                        win.configure(width=560, height=430)
                        x11.screen.sync()
                        time.sleep(.4)
                        x11.key("space")
                        if len(nics) >= 2:
                            for _ in nics[1:]:
                                x11.key("Down")
                            x11.key("space")
                        x11.key("Down")
                        x11.key("space")
                        assert json.loads(policy.read_text()) == selected
                        x11.key("Return")
                        x11.wait_for(lambda: json.loads(policy.read_text()) == [], "system route not restored")
                actual = routes.read_text().splitlines()
                assert actual == expected, (name, actual, expected)
                print(name, actual, flush=True)
                x11.key("q", "Alt_L")
                time.sleep(.5)
            finally:
                if app.poll() is None:
                    app.terminate()
                    app.wait(timeout=6)
        verify_local_socket(executable, server, client, env)
    finally:
        x11.screen.close()


def verify_local_socket(executable, server, client, env):
    """Exercise the full GUI → SSH → fd helper path. Stop at the SSH banner."""
    route_dir = client / "data/ssh-routes-v1"
    route_dir.mkdir(parents=True, exist_ok=True)
    (server / "bin/ssh").write_text('#!/bin/sh\nexec /usr/bin/ssh -F "$FIXTURE/local.conf" "$@"\n')
    # Exercise both directions of the override. Even a usable global route
    # must not rescue an unreachable workspace-specific selection.
    scope = hashlib.sha256(b"looptest\0~/northstar").hexdigest()
    for default, override in ((["missing-test0"], None), (["missing-test0", "lo"], None),
                              (["lo"], ["missing-test0"]), (["missing-test0"], ["lo"])):
        names = override or default
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            listener.listen(1)
            listener.settimeout(4)
            port = listener.getsockname()[1]
            (server / "local.conf").write_text(
                f"Host looptest\n HostName 127.0.0.1\n Port {port}\n AddressFamily inet\n")
            (route_dir / "interfaces.json").write_text(json.dumps(default))
            entries = [{"ids": [scope], "names": override}] if override else []
            (route_dir / "workspaces.json").write_text(json.dumps(entries))
            before = set(route_dir.glob("*.json"))
            app = subprocess.Popen([executable, "--fresh", "looptest:~/northstar"], cwd=client, env=env)
            try:
                x11.window()
                if "lo" in names:
                    conn, _ = listener.accept()
                    with conn:
                        conn.settimeout(3)
                        assert conn.recv(256).startswith(b"SSH-2.0-")
                        assert "lo" in [p.read_text() for p in (route_dir / "active").iterdir()]
                else:
                    x11.wait_for(lambda: set(route_dir.glob("*.json")) - before, "missing failure record")
                    listener.setblocking(False)
                    try:
                        listener.accept()
                    except BlockingIOError:
                        pass
                    else:
                        raise AssertionError("unexpected connection on an unselected device")
                print("GUI + OpenSSH loopback", default, "override", override, flush=True)
            finally:
                if app.poll() is None:
                    app.terminate()
                    app.wait(timeout=6)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as sandbox:
        verify(str(Path(sys.argv[1]).resolve()), Path(sandbox), Path(sys.argv[2]))
