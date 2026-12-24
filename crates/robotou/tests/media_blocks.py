"""Exercise the packaged libmpv bridge with an MP4 containing a sparse 160 MiB free atom."""
import json
import os
from pathlib import Path
import select
import socket
import subprocess
import sys
import tempfile
import threading
import time


def verify(exe, root):
    clip = root / "clip.mp4"
    subprocess.run(["ffmpeg", "-loglevel", "error", "-f", "lavfi", "-i",
                    "color=blue:s=160x96:r=10:d=6", "-an", "-c:v", "libx264",
                    "-movflags", "+faststart", str(clip)], check=True)
    data = clip.read_bytes()
    # Put the header and data after a leading free atom. Adjust the sample offset too.
    gap = 160 << 20
    at = data.index(b"stco") + 12
    location = int.from_bytes(data[at:at+4], "big")
    data = data[:at] + (location + gap).to_bytes(4, "big") + data[at+4:]
    with clip.open("wb") as file:
        header = int.from_bytes(data[:4], "big")
        file.write(data[:header])
        file.write(gap.to_bytes(4, "big") + b"free")
        file.seek(gap + header)
        file.write(data[header:])
    seen = []
    parent, child = socket.socketpair()

    def serve():
        with parent, clip.open("rb") as file:
            while True:
                raw = parent.recv(8, socket.MSG_WAITALL)
                if not raw:
                    break
                offset = int.from_bytes(raw, "little")
                file.seek(offset)
                seen.append(offset)
                parent.sendall(file.read(512 << 10))

    thread = threading.Thread(target=serve, daemon=True)
    thread.start()
    env = dict(os.environ, ROBOTOU_HOME=str(root), HOME=str(root))
    proc = subprocess.Popen([exe, "__media_v1"], pass_fds=(child.fileno(),), env=env,
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE)

    def send(obj):
        proc.stdin.write(json.dumps(obj).encode() + b"\n")
        proc.stdin.flush()

    try:
        send(["rtmedia://track.mp4", child.fileno(), clip.stat().st_size])
        child.close()
        ready = sought = False
        for _ in range(160):
            actions = [{"Speed": 1}, {"Percent": 60}] if ready and not sought else []
            sought |= bool(actions)
            send({"size": [160, 96], "actions": actions})
            assert select.select([proc.stdout], [], [], 6)[0], "media helper stalled"
            reply = json.loads(proc.stdout.readline())
            status = reply["status"]
            if reply["frame"]:
                pixels = proc.stdout.read(160*96*4)
                assert len(pixels) == 160*96*4
                if max(pixels[2::4]) > 160 and not ready:
                    assert status["paused"] and status["seekable"]
                    ready = True
            if sought and status["position"] > 2.5 and status["speed"] == 1.25:
                break
            time.sleep(.04)
        else:
            raise AssertionError((status, seen[:8]))
        assert any(offset >= gap for offset in seen) and len(seen) < 32, seen[:32]
        print("Large MP4 random read, speed and seek passed", len(seen), "blocks")
    finally:
        child.close()
        proc.kill()
        proc.wait(timeout=5)
        thread.join(timeout=2)
        assert not thread.is_alive()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        verify(str(Path(sys.argv[1]).resolve()), Path(tmp))
