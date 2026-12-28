"""分段并行下载，支持断点续传。

下载接口返回的 range_size（10 MB）是服务端期望的单次请求大小。实测不带结束位置地请求
始终不超过约 100 KB/s，按该大小分段最高可到单连接 2 MB/s 以上（随 CDN 节点波动）。
"""
import json
import os
import threading
import time
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
from pathlib import Path

import requests

from .errors import NotLoggedIn, QuarkError
from .names import local_name

CONNECTIONS = 3
ATTEMPTS = 6  # 连续无进展的次数，等待合计约 1 分钟
DEFAULT_SEGMENT = 10 * 1024 * 1024


class _Changed(Exception):
    """云端文件内容变了，已下载的部分不能再用。"""


class _Stopped(Exception):
    pass


class _State:
    """.part 文件与记录已完成分段的 .part.json。"""

    def __init__(self, dest, ident, size, segment):
        self.part = dest.with_name(dest.name + ".part")
        self.meta = dest.with_name(dest.name + ".part.json")
        self.ident = {**ident, "size": size, "segment": segment}
        self.size, self.segment = size, segment
        self.count = -(-size // segment)
        self.etag, self.done = None, set()
        try:
            saved = json.loads(self.meta.read_text(encoding="utf-8"))
            if saved["ident"] == self.ident and self.part.stat().st_size == size:
                self.etag, self.done = saved["etag"], set(saved["done"])
                return
        except (OSError, ValueError, KeyError, TypeError):
            pass
        self.reset()

    def reset(self):
        self.etag, self.done = None, set()
        self.meta.unlink(missing_ok=True)
        with open(self.part, "wb") as f:
            f.truncate(self.size)

    def bounds(self, i):
        return i * self.segment, min((i + 1) * self.segment, self.size) - 1

    def done_bytes(self):
        return sum(b - a + 1 for a, b in map(self.bounds, self.done))

    def finish(self, i):
        self.done.add(i)
        tmp = self.meta.with_name(self.meta.name + ".tmp")
        tmp.write_text(json.dumps({"ident": self.ident, "etag": self.etag,
                                   "done": sorted(self.done)}), encoding="utf-8")
        os.replace(tmp, self.meta)


class Downloader:
    def __init__(self, client, connections=CONNECTIONS):
        self.client = client
        self.connections = connections
        self.lock = threading.Lock()

    def download(self, fid, dest=".", progress=None, overwrite=False):
        item = self.client.download_url(fid)
        dest = Path(dest)
        if dest.is_dir():
            name = local_name(item["file_name"])
            if name is None:
                raise QuarkError("bad_name", "远端文件名无效，请指定保存的文件名")
            dest = dest / name
        if dest.exists() and not overwrite:
            raise FileExistsError(f"文件已存在：{dest}")
        state = _State(dest, {"fid": fid, "updated_at": item.get("updated_at")},
                       item.get("size") or 0, item.get("range_size") or DEFAULT_SEGMENT)
        failures = 0
        while len(state.done) < state.count:
            before = len(state.done)
            try:
                if item is None:  # 直链会过期，重试时重新获取
                    item = self.client.download_url(fid)
                self._round(item["download_url"], state, progress)
                continue
            except NotLoggedIn:
                raise
            except _Changed:
                state.reset()
                error = "云端文件已变化"
            except (requests.RequestException, QuarkError) as e:
                error = str(e) if isinstance(e, QuarkError) else type(e).__name__
            failures = 1 if len(state.done) > before else failures + 1  # 有进展就重新计数
            if failures >= ATTEMPTS:
                raise QuarkError("incomplete", f"下载中断（{error}）：已完成 {state.done_bytes()}/"
                                               f"{state.size} 字节，重新运行可续传")
            item = None
            time.sleep(min(2 ** failures, 30))
        os.replace(state.part, dest)
        state.meta.unlink(missing_ok=True)
        return dest

    def _round(self, url, state, progress):
        """并行下载所有未完成的分段；出错后不再开始新的分段，等进行中的分段结束再抛出。"""
        stop, active = threading.Event(), {}
        todo = [i for i in range(state.count) if i not in state.done]

        def report():
            if progress:
                with self.lock:
                    now = state.done_bytes() + sum(active.values())
                progress(now, state.size)

        with ThreadPoolExecutor(self.connections) as pool:
            pending = {pool.submit(self._segment, url, state, i, stop, active) for i in todo}
            error = None
            try:
                while pending:
                    finished, pending = wait(pending, timeout=0.5, return_when=FIRST_COMPLETED)
                    for f in finished:
                        if not f.cancelled() and f.exception() and error is None:
                            error = f.exception()
                            pending = {p for p in pending if not p.cancel()}
                    report()
            finally:
                # 出错或 Ctrl-C 时让其它线程尽快退出
                stop.set()
                for f in pending:
                    f.cancel()
            if error:
                raise error

    def _segment(self, url, state, i, stop, active):
        start, end = state.bounds(i)
        want, got = end - start + 1, 0
        try:
            if stop.is_set():
                raise _Stopped
            headers = {"Range": f"bytes={start}-{end}", "Accept-Encoding": "identity"}
            with self.client.session.get(url, headers=headers, stream=True, timeout=(20, 60)) as r:
                if r.status_code != 206 or not r.headers.get("Content-Range", "").startswith(f"bytes {start}-{end}/"):
                    raise QuarkError(r.status_code, "下载直链请求失败")
                with self.lock:
                    if state.etag is None:
                        state.etag = r.headers.get("ETag")
                    elif state.etag != r.headers.get("ETag"):
                        raise _Changed
                with open(state.part, "r+b") as f:
                    f.seek(start)
                    for chunk in r.iter_content(1 << 17):
                        if stop.is_set():
                            raise _Stopped
                        got += len(chunk)
                        if got > want:
                            raise QuarkError("bad_range", "服务端返回的数据超出请求范围")
                        f.write(chunk)
                        with self.lock:
                            active[i] = got
                    f.flush()
                    os.fsync(f.fileno())  # 先落盘再记录完成，避免断电后误认为已下载
            if got != want:
                raise requests.ConnectionError("连接提前结束")
            with self.lock:
                active.pop(i, None)
                state.finish(i)
        finally:
            with self.lock:
                active.pop(i, None)
