"""OpenSSH FD handoff on loopback only. No login, accounts or host keys."""
import json
from pathlib import Path
import socket
import subprocess
import sys
import tempfile


def run(exe, home, names, expected):
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        listener.settimeout(2)
        host, port = listener.getsockname()
        root = home / "data/ssh-routes-v1"
        lease = root / "active/lease"
        lease.parent.mkdir(parents=True, exist_ok=True)
        lease.touch()
        route = dict(host=host, port=port, family="any", timeout=2, names=names,
                     root=str(root), lease=str(lease))
        env = dict(HOME=str(home), ROBOTOU_HOME=str(home), PATH="/usr/bin:/bin", ROBOTOU_SSH_EXE=str(exe),
                   ROBOTOU_SSH_ROUTE_V1=json.dumps(route))
        args = ["ssh", "-F", "/dev/null", "-T", "-o", "BatchMode=yes",
                "-o", "ProxyUseFdpass=yes", "-o", 'ProxyCommand="$ROBOTOU_SSH_EXE" __ssh_route_v1',
                "-p", str(port), host]
        before = set(root.glob("*.json"))
        # On retry, a recent failure should lose to the healthy second device.
        for attempt in range(2 if len(names) > 1 else 1):
            with subprocess.Popen(args, env=env, stdin=subprocess.DEVNULL, stderr=subprocess.PIPE) as p:
                try:
                    try:
                        conn, _ = listener.accept()
                    except TimeoutError:
                        assert not expected, p.stderr.read() if p.poll() is not None else "no connection"
                        assert b"robotou-route-unreachable" in p.communicate(timeout=3)[1]
                    else:
                        with conn:
                            conn.settimeout(2)
                            assert expected and conn.recv(256).startswith(b"SSH-2.0-")
                            assert lease.read_text() == "lo"
                finally:
                    p.terminate()
                    p.wait(timeout=3)
            records = [json.loads(path.read_text()) for path in set(root.glob("*.json")) - before]
            assert len(records) == len(names)
            assert sum(row["failures"] for row in records) == int("missing-test0" in names), attempt
    print("OK", names, flush=True)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as folder:
        for names, expected in [(["missing-test0"], False), (["lo"], True),
                                (["missing-test0", "lo"], True)]:
            run(Path(sys.argv[1]).resolve(), Path(folder) / "-".join(names), names, expected)
