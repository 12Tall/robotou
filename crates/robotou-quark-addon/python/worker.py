"""Local quarkpan worker. Only explicit file operations cross the pipe."""
import json
import resource
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path.cwd()))
profile = Path(sys.argv[1]) / "session.json"
try:
    from quarkpan import NotLoggedIn, QuarkClient, QuarkError
except ImportError:
    sys.exit(2)

LIMIT = int(sys.argv[2])
MAX_METADATA = int(sys.argv[3])
resource.setrlimit(resource.RLIMIT_FSIZE, (LIMIT, LIMIT))


def entry(row, parent):
    directory = row.get("dir", not row.get("file", True))
    if not isinstance(directory, bool):
        raise ValueError()
    return {
        "fid": row["fid"],
        "parent_fid": row.get("pdir_fid", parent),
        "filename": row["file_name"],
        "file_type": 0 if directory else 1,
        "size": 0 if directory else row["size"],
        "updated_at": row.get("updated_at"),
        "content_hash": row.get("md5"),
    }


def run(client, request):
    op = request["op"]
    if op == "ping":
        client.member()
        return None
    fid = request["fid"]
    if op == "list":
        rows = []
        budget = MAX_METADATA
        for index, row in enumerate(client.list(fid)):
            item = entry(row, fid)
            budget -= len(json.dumps(item)) + 2
            if index >= request["limit"] or budget < 0:
                raise OverflowError()
            rows.append(item)
        return rows
    if op == "mkdir":
        return client.mkdir(request["name"], fid)
    if op == "move":
        client.move([request["source"]], fid)
        return request["source"]
    if op == "rename":
        client.rename(request["source"], request["name"])
        return request["source"]
    if op == "upload":
        last = 0.0

        def progress(sent, total):
            nonlocal last
            now = time.monotonic()
            if now - last >= 0.25 or sent == total:
                print(json.dumps({"progress": [sent, total]}), flush=True)
                last = now

        return client.upload(Path(request["path"]), fid, progress=progress)["fid"]
    if op != "get":
        raise ValueError()

    def verify():
        row = entry(client.info(fid), None)
        if (row["fid"] != fid or row["file_type"] != 1 or
                row["filename"] != request["name"] or row["size"] != request["size"]):
            raise Changed()
        return row["updated_at"], row["content_hash"]

    version = verify()
    client.download(fid, Path(request["path"]))
    if verify() != version:
        raise Changed()
    return version


class Changed(Exception):
    pass


def show(url):
    print(json.dumps({"qr": url}), flush=True)


class SignIn(QuarkClient):
    """Let the active picker accept the login before it becomes persistent."""
    pending = True

    def save(self):
        if self.pending:
            print('{"approved":true}', flush=True)
            if sys.stdin.buffer.readline() != b"accept\n":
                sys.exit(0)
            self.pending = False
            self.cookie_file = profile
        super().save()


client = None
for line in sys.stdin.buffer:
    try:
        request = json.loads(line)
        if request["op"] == "login":
            # A fresh login uses no browser profile or previously issued session.
            fresh = SignIn(cookie_file=Path.cwd() / "unused")
            fresh.login(show, timeout=300)
            client = fresh
            result = None
        elif client is None and not profile.exists():
            print('{"error":3}', flush=True)
            continue
        else:
            if client is None:
                try:
                    client = QuarkClient(cookie_file=profile)
                except (ValueError, KeyError, TypeError):
                    # A damaged profile must still allow a fresh scan.
                    print('{"error":3}', flush=True)
                    continue
            result = run(client, request)
        reply = json.dumps({"ok": result}, ensure_ascii=True)
    except NotLoggedIn:
        # The picker starts a new scan for interactive reads only.
        client = None
        reply = '{"error":3}'
    except QuarkError as exc:
        # Send only a fixed error category, never the provider's response.
        reply = '{"error":7}' if exc.code == 23008 else '{"error":1}'
    except OverflowError:
        reply = '{"error":4}'
    except Changed:
        reply = '{"error":5}'
    except (KeyError, TypeError, ValueError):
        reply = '{"error":6}'
    except Exception:
        reply = '{"error":1}'
    print(reply, flush=True)
