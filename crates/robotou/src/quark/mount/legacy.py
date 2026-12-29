"""SSH bridge for the fixed Robotou-Quark mount on linux.10 through linux.12."""
import hashlib
import os
import signal
import subprocess
import sys
import tempfile


def read_exact(fd, n):
    data = bytearray()
    while len(data) < n:
        part = os.read(fd, n - len(data))
        if not part:
            raise EOFError
        data.extend(part)
    return bytes(data)


def bridge(binary, base, point):
    # Only the old helper gets a temporary HOME. It reads the manifest and
    # subsequent replies directly from stdin. EOF detaches its FUSE session.
    with subprocess.Popen([binary, "__quark_mount_rw_v2"],
                          env=dict(os.environ, HOME=base),
                          stdout=subprocess.PIPE, bufsize=0) as child:
        pipe = child.stdout.fileno()
        if read_exact(pipe, 4) != b"RQW2":
            os.write(1, b"!VER")
            return
        os.write(1, b"RQW2")
        if read_exact(pipe, 4) != b"OPEN" or not os.path.ismount(point):
            os.write(1, b"!MNT")
            return
        target = os.path.relpath(point)
        try:
            os.symlink(target, ".drive")
            made = os.lstat(".drive")
        except OSError:
            os.write(1, b"!PTH")
            return
        try:
            os.write(1, b"OPEN")
            while True:
                data = os.read(pipe, 65536)
                if not data:
                    break
                sys.stdout.buffer.write(data)
                sys.stdout.buffer.flush()
        finally:
            if (os.path.islink(".drive") and os.readlink(".drive") == target
                    and os.path.samestat(made, os.lstat(".drive"))):
                os.unlink(".drive")


def main(binary):
    # Read exactly the native length-prefixed path. Never interpolate paths
    # into the shell or use an existing .drive, even a dangling link.
    code = b"!DIR"
    try:
        length = int.from_bytes(read_exact(0, 4), "big")
        if not 1 <= length <= 4096:
            raise ValueError
        root = os.fsdecode(read_exact(0, length))
        if (root == "/" or not os.path.isabs(root) or os.path.realpath(root) != root
                or ".drive" in root.split("/") or os.stat(root).st_mode & 0o002):
            raise ValueError
        os.chdir(root)
        code = b"!OLD"
        if os.path.lexists(".drive"):
            raise FileExistsError
        code = b"!DEV"
        os.close(os.open("/dev/fuse", os.O_RDWR))
        code = b"!PTH"
        os.umask(0o077)
        signal.signal(signal.SIGHUP, signal.SIG_IGN)
        # Keep the target inside the workspace for the application and plugin
        # path checks. Never walk the mount or recursively remove a directory.
        base = tempfile.mkdtemp(prefix=".robotou-quark-", dir=root)
        guard = os.lstat(base)
        point = os.path.join(base, "Robotou-Quark")
        ignore = os.path.join(base, ".gitignore")
        marker = None
        try:
            with open(ignore, "x") as f:
                f.write("*\n")
                marker = os.fstat(f.fileno())
            code = None
            bridge(binary, base, point)
        finally:
            if os.path.samestat(guard, os.lstat(base)):
                if os.path.isdir(point):
                    os.rmdir(point)
                if marker and os.path.samestat(marker, os.lstat(ignore)):
                    os.unlink(ignore)
                os.rmdir(base)
    except (OSError, ValueError, EOFError):
        if code:
            os.write(1, code)
        return 1


def bundled(expected):
    # Only the client build's own executable travels over the existing SSH
    # channel. Never run anything from the workspace or overwrite the server.
    os.write(1, b"PACK")
    length = int.from_bytes(read_exact(0, 4), "big")
    if not 1 <= length <= 8 * 1024 * 1024:
        raise ValueError
    data = read_exact(0, length)
    if hashlib.sha256(data).hexdigest() != expected:
        raise ValueError
    try:
        with tempfile.TemporaryDirectory(prefix="robotou-fuse-", dir="/tmp") as private:
            path = os.path.join(private, "workspace")
            with open(path, "xb") as out:
                out.write(data)
            os.chmod(path, 0o700)
            # A newer glibc may be required. Probe before handing over stdin.
            if subprocess.call([path, "--probe"], stdin=subprocess.DEVNULL) != 0:
                return None
            child = subprocess.Popen([path])
    except OSError:
        # E.g. noexec /tmp. Stdin still starts with the workspace frame.
        return None
    return child.wait()


if len(sys.argv) == 4:
    status = bundled(sys.argv[2])
    if status is not None:
        sys.exit(status)
    if int(sys.argv[3]) >= 13:
        os.execv(sys.argv[1], [sys.argv[1], "__quark_workspace_v1"])
sys.exit(main(sys.argv[1]))
