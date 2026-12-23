"""Offline WYSIWYG editor. The web process sees one note, never the database."""
import gzip
import json
import os
from pathlib import Path
import sqlite3
import sys
import unicodedata

config = json.loads(sys.stdin.buffer.readline())
bundle = sys.stdin.buffer.read()
path = Path(config["file"])
if path.is_symlink() or not path.is_file():
    sys.exit(1)
db = sqlite3.connect(path.absolute().as_uri() + "?mode=rw", uri=True, timeout=0.2)
db.execute("PRAGMA trusted_schema=OFF")
key = config["key"]


def tr(en, zh):
    return zh if config["zh"] else en


def persist(data):
    global key
    try:
        title = data["title"].strip()
        body = data["body"]
        if not title or len(title.encode()) > 1024 or any(unicodedata.category(c) == "Cc" for c in title):
            raise ValueError(tr("Enter a single-line title (up to 1 KiB).", "请输入单行标题，最多 1 KiB。"))
        if "\0" in body or len(body.encode()) > 1 << 20:
            raise ValueError(tr("Memo body must be at most 1 MiB.", "正文最多 1 MiB。"))
        with db:
            if key:
                cur = db.execute("UPDATE memos SET title=?,body=?,updated=unixepoch(),revision=revision+1 "
                                 "WHERE id=? AND revision=?", (title, body, *key))
                if cur.rowcount != 1:
                    raise ValueError(tr("Changed elsewhere. Copy this edit before reopening.",
                                        "其他窗口已更新。请复制当前内容，再重新打开。"))
                saved = [key[0], key[1] + 1]
            else:
                cur = db.execute("INSERT INTO memos(title,body) VALUES(?,?)", (title, body))
                saved = [cur.lastrowid, 1]
        key = saved
        answer = [True, tr("Saved", "已保存")]
    except (ValueError, KeyError, AttributeError, TypeError, sqlite3.Error) as error:
        answer = [False, str(error) if type(error) is ValueError else tr("Could not save.", "保存失败，内容仍在。")]
    return answer

def current_note():
    if not key:
        return "", ""
    row = db.execute("SELECT title,body FROM memos WHERE id=? AND revision=?", key).fetchone()
    if not row:
        sys.exit(1)
    return row


try:
    if sys.platform != "linux" or os.getenv("ROBOTOU_MEMO_RENDERER") == "qt":
        raise ImportError
    import gi

    gi.require_version("Gtk", "3.0")
    gi.require_version("WebKit2", "4.1")
    from gi.repository import Gtk, WebKit2
    portable = False
except (ImportError, ValueError):
    portable = True
