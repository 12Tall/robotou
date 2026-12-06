#!/usr/bin/env python3
"""A sample robotou plugin, with nothing but Python's standard library.

robotou starts it with its folder as the current directory and talks to it over stdin and
stdout: one JSON-RPC 2.0 message per line. Anything else it writes (print to stderr, say) goes
to its log, <data>/logs/plugins/todos.log.
"""

import json
import sys

PATTERN = r"\b(TODO|FIXME)\b"

next_id = 0
# Requests sent to robotou, by id: what to do with the answer.
pending = {}
settings = {}


def send(message):
    message["jsonrpc"] = "2.0"
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def answer(id, result=None, error=None):
    if error is None:
        send({"id": id, "result": result if result is not None else {}})
    else:
        send({"id": id, "error": {"code": -32000, "message": error}})


def ask(method, params, then):
    """Asks robotou; `then(result, error)` runs with its answer."""
    global next_id
    next_id += 1
    pending[next_id] = then
    send({"id": next_id, "method": method, "params": params})


def notify(text):
    send({"method": "ui/notify", "params": {"text": text}})


def search(dir, then):
    params = {"pattern": PATTERN, "max": settings.get("max", 200)}
    if dir:
        params["dir"] = dir
    ask("files/search", params, then)


def show_list(title, result, error):
    if error:
        return notify(f"cannot search: {error}")
    text = result.get("text", "").strip()
    if not text or text == "no matches":
        return notify("no TODOs")
    lines = [f"- `{line}`" for line in text.splitlines()]
    page = f"# {title}\n\n" + "\n".join(lines) + "\n"
    ask("ui/show", {"title": title, "text": page, "markdown": True}, lambda r, e: None)


def run_command(id, command):
    if command == "list":
        search(None, lambda r, e: show_list("TODOs", r, e))
    elif command == "here":

        def got_active(active, error):
            if error or not active:
                return notify(error or "no file is open in the editor")
            path = active["path"]

            def got_text(result, error):
                if error:
                    return notify(error)
                found = [
                    f"{n}: {line.strip()}"
                    for n, line in enumerate(result["text"].splitlines(), 1)
                    if "TODO" in line or "FIXME" in line
                ]
                if not found:
                    return notify(f"no TODOs in {path}")
                page = f"# TODOs of {path}\n\n" + "\n".join(f"- {f}" for f in found) + "\n"
                ask("ui/show", {"title": f"TODOs: {path}", "text": page, "markdown": True},
                    lambda r, e: None)

            ask("files/read", {"path": path}, got_text)

        ask("editor/active", {}, got_active)
    else:
        return answer(id, error=f"no command {command}")
    answer(id)


def call_tool(id, name, arguments):
    if name != "find_todos":
        return answer(id, error=f"no tool {name}")

    def found(result, error):
        if error:
            answer(id, {"content": [{"type": "text", "text": error}], "isError": True})
        else:
            answer(id, {"content": [{"type": "text", "text": result.get("text", "")}]})

    search(arguments.get("dir"), found)


def on_saved(path):
    def counted(result, error):
        text = (result or {}).get("text", "")
        count = sum(1 for line in text.splitlines() if line.startswith(path + ":"))
        if count:
            notify(f"{path}: {count} TODO(s) left")

    ask("files/search", {"pattern": PATTERN, "max": 500}, counted)


def main():
    global settings
    for line in sys.stdin:
        try:
            message = json.loads(line)
        except ValueError:
            continue
        method = message.get("method")
        params = message.get("params") or {}
        id = message.get("id")
        if method is None:
            # An answer of robotou's.
            then = pending.pop(id, None)
            if then:
                error = message.get("error")
                then(message.get("result"), error and error.get("message"))
        elif method == "initialize":
            settings = params.get("settings") or {}
            print(f"started in {params['workspace']['root']}", file=sys.stderr)
            answer(id)
        elif method == "command/run":
            run_command(id, params.get("id"))
        elif method == "tools/call":
            call_tool(id, params.get("name"), params.get("arguments") or {})
        elif method == "event/saved":
            on_saved(params["path"])
        elif method == "shutdown":
            answer(id)
            return
        elif id is not None:
            answer(id, error=f"unknown method {method}")


if __name__ == "__main__":
    main()
