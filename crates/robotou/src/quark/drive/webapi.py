"""Local quarkpan worker. Only explicit file operations cross the pipe."""
import json
import resource
import sys
from pathlib import Path

sys.path.insert(0, sys.argv[1])
try:
    from quarkpan import NotLoggedIn, QuarkClient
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
        return client.upload(Path(request["path"]), fid)["fid"]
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


client = None
for line in sys.stdin.buffer:
    try:
        if client is None:
            client = QuarkClient()
        result = run(client, json.loads(line))
        reply = json.dumps({"ok": result}, ensure_ascii=True)
    except NotLoggedIn:
        # Wait for the user to authorize again outside robotou.
        client = None
        reply = '{"error":3}'
    except OverflowError:
        reply = '{"error":4}'
    except Changed:
        reply = '{"error":5}'
    except (KeyError, TypeError, ValueError):
        reply = '{"error":6}'
    except Exception:
        reply = '{"error":1}'
    print(reply, flush=True)
