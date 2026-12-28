"""Per-tab Python interpreter. Only started after the user confirms execution."""
import ast
import asyncio
import base64
import contextlib
import inspect
import io
import json
import os
import sys
import traceback

# Keep the protocol separate from print(), input(), native extensions and subprocesses.
reader = os.fdopen(os.dup(0), "rb")
writer = os.fdopen(os.dup(1), "w", encoding="utf-8")
with open(os.devnull, "r+b") as null:
    for fd in (0, 1, 2):
        os.dup2(null.fileno(), fd)

sys.path.insert(0, os.getcwd())
os.environ.setdefault("MPLBACKEND", "Agg")
scope = {"__name__": "__main__"}
limit = 512 * 1024


class Stream(io.TextIOBase):
    def __init__(self, name):
        self.name = name

    def write(self, text):
        global remaining
        if text and remaining > 0:
            part = text[:remaining]
            remaining -= len(part)
            if outputs and outputs[-1].get("name") == self.name:
                outputs[-1]["text"] += part
            elif len(outputs) < 1024:
                outputs.append(dict(output_type="stream", name=self.name, text=part))
            else:
                remaining = 0
        return len(text)


def display(*values, result=False):
    global remaining
    for obj in values:
        if remaining <= 0 or len(outputs) >= 1024:
            remaining = 0
            break
        text = repr(obj)[:remaining]
        remaining -= len(text)
        data = {"text/plain": text}
        png = getattr(obj, "_repr_png_", None)
        if callable(png):
            image = png()
            if isinstance(image, tuple):
                image = image[0]
            if isinstance(image, bytes):
                image = base64.b64encode(image).decode("ascii")
            if isinstance(image, str) and len(image) <= remaining:
                data["image/png"] = image
                remaining -= len(image)
        record = dict(output_type="display_data", data=data, metadata={})
        if result:
            record.update(output_type="execute_result", execution_count=count)
        outputs.append(record)


scope["display"] = display


def evaluate(tree, mode, name):
    code = compile(tree, name, mode, flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT)
    value = eval(code, scope)
    return asyncio.run(value) if code.co_flags & inspect.CO_COROUTINE else value


def run(source):
    global remaining
    name = f"<cell {count}>"
    tree = ast.parse(source, filename=name)
    last = None
    if tree.body and isinstance(tree.body[-1], ast.Expr):
        last = tree.body.pop().value
    evaluate(tree, "exec", name)
    if last is not None:
        value = evaluate(ast.Expression(last), "eval", name)
        if value is not None and not source.rstrip().endswith(";"):
            scope["_"] = value
            display(value, result=True)
    pyplot = sys.modules.get("matplotlib.pyplot")
    if pyplot is not None:
        for number in pyplot.get_fignums():
            fig = pyplot.figure(number)
            try:
                if remaining > 0:
                    data = io.BytesIO()
                    fig.savefig(data, format="png")
                    encoded = base64.b64encode(data.getvalue()).decode("ascii")
                    if len(encoded) <= remaining:
                        outputs.append(dict(output_type="display_data", metadata={},
                                            data={"image/png": encoded}))
                        remaining -= len(encoded)
            finally:
                pyplot.close(fig)



for count, line in enumerate(reader, 1):
    outputs = []
    remaining = limit
    with contextlib.redirect_stdout(Stream("stdout")), contextlib.redirect_stderr(Stream("stderr")):
        try:
            run(json.loads(line))
        except BaseException as exc:
            trace = traceback.format_exception(type(exc), exc, exc.__traceback__)
            outputs.append(dict(output_type="error", ename=type(exc).__name__,
                                evalue=str(exc)[:4096], traceback=["".join(trace)[-32768:]]))
    if remaining == 0:
        outputs.append(dict(output_type="stream", name="stderr", text="[… output truncated …]"))
    writer.write(json.dumps(dict(execution_count=count, outputs=outputs), ensure_ascii=False) + "\n")
    writer.flush()
