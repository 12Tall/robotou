"""文件上传：预上传 → 秒传检查 → 分片直传 OSS → 合并 → 完成。每传完一片就记录进度，可续传。"""
import base64
import hashlib
import io
import json
import mimetypes
import time
from email.utils import formatdate
from pathlib import Path

import requests

from .errors import NotLoggedIn, QuarkError
from .session import write_private_json

OSS_UA = "aliyun-sdk-js/6.6.1 Chrome 98.0.4758.80 on Windows 10 64-bit"
PART_ATTEMPTS = 6  # 等待合计约 1 分钟
FINISH_ATTEMPTS = 4
STATE_DAYS = 7
PRE_FIELDS = ("task_id", "auth_info", "upload_id", "obj_key", "bucket", "upload_url", "callback", "fid")


class UploadError(Exception):
    pass


class _Gone(Exception):
    """服务端的上传任务不存在：已过期，或已经合并完成。"""


class _PartBody(io.BytesIO):
    """以文件对象形式发送，底层会分小块写出：超时按小块计算，慢速上行也不会整片超时。"""

    def __init__(self, data, on_sent=None):
        super().__init__(data)
        self.on_sent = on_sent

    def read(self, size=-1):
        chunk = super().read(size)
        if chunk and self.on_sent:
            self.on_sent(self.tell())
        return chunk


def hash_file(path):
    md5, sha1 = hashlib.md5(), hashlib.sha1()
    with open(path, "rb") as f:
        while chunk := f.read(1 << 20):
            md5.update(chunk)
            sha1.update(chunk)
    return md5.hexdigest(), sha1.hexdigest()


class Uploader:
    def __init__(self, client, oss=None):
        self.client = client
        # OSS 使用独立会话，不携带网盘 Cookie
        self.oss = oss or requests.Session()

    def _auth(self, pre, meta):
        try:
            return self.client.request("POST", "/file/upload/auth", body={
                "task_id": pre["task_id"], "auth_info": pre["auth_info"],
                "auth_meta": meta})["auth_key"]
        except QuarkError as e:
            # 只有明确表示任务不存在时才放弃进度，其它错误可能是临时的
            if e.code == 404 or (e.code == 14001 and "UploadId" in e.message):
                raise _Gone from None
            raise

    @staticmethod
    def _url(pre):
        endpoint = pre["upload_url"].split("://", 1)[-1]
        return f"https://{pre['bucket']}.{endpoint}/{pre['obj_key']}"

    def _put_part(self, pre, mime, number, data, on_sent=None):
        error = None
        for attempt in range(PART_ATTEMPTS):
            if attempt:
                time.sleep(min(2 ** attempt, 30))
            date = formatdate(usegmt=True)
            try:
                key = self._auth(pre, (
                    f"PUT\n\n{mime}\n{date}\nx-oss-date:{date}\nx-oss-user-agent:{OSS_UA}\n"
                    f"/{pre['bucket']}/{pre['obj_key']}?partNumber={number}&uploadId={pre['upload_id']}"))
                r = self.oss.put(self._url(pre), data=_PartBody(data, on_sent), timeout=(20, 120),
                                 params={"partNumber": number, "uploadId": pre["upload_id"]},
                                 headers={"Authorization": key, "Content-Type": mime,
                                          "Referer": "https://pan.quark.cn/", "x-oss-date": date,
                                          "x-oss-user-agent": OSS_UA})
            except requests.RequestException as e:
                error = type(e).__name__
                continue
            if r.status_code == 200:
                return r.headers["ETag"]
            if r.status_code == 409 and "PartAlreadyExist" in r.text:
                # 分片其实已传到，只是响应丢失或没来得及记录。分片不能重传，它的 ETag 就是内容的
                # MD5；万一内容不同，合并时服务端会因 ETag 不符而拒绝，不会产生错误的文件
                return f'"{hashlib.md5(data).hexdigest().upper()}"'
            if r.status_code == 404:
                raise _Gone
            error = f"HTTP {r.status_code}"
            if r.status_code < 500:
                break
        raise UploadError(f"第 {number} 个分片上传失败（{error}），重新运行可续传")

    def _commit(self, pre, etags):
        parts = "".join(f"<Part>\n<PartNumber>{i}</PartNumber>\n<ETag>{e}</ETag>\n</Part>\n"
                        for i, e in enumerate(etags, 1))
        xml = ('<?xml version="1.0" encoding="UTF-8"?>\n<CompleteMultipartUpload>\n'
               f"{parts}</CompleteMultipartUpload>").encode()
        md5 = base64.b64encode(hashlib.md5(xml).digest()).decode()
        callback = base64.b64encode(json.dumps(pre["callback"], separators=(",", ":")).encode()).decode()
        date = formatdate(usegmt=True)
        key = self._auth(pre, (
            f"POST\n{md5}\napplication/xml\n{date}\nx-oss-callback:{callback}\nx-oss-date:{date}\n"
            f"x-oss-user-agent:{OSS_UA}\n/{pre['bucket']}/{pre['obj_key']}?uploadId={pre['upload_id']}"))
        r = self.oss.post(self._url(pre), data=xml, timeout=(20, 120),
                          params={"uploadId": pre["upload_id"]},
                          headers={"Authorization": key, "Content-MD5": md5,
                                   "Content-Type": "application/xml",
                                   "Referer": "https://pan.quark.cn/", "x-oss-callback": callback,
                                   "x-oss-date": date, "x-oss-user-agent": OSS_UA})
        if r.status_code == 404:
            raise _Gone
        if r.status_code != 200:
            raise UploadError(f"合并分片失败：HTTP {r.status_code}，重新运行可重试")

    def _finish(self, pre):
        for attempt in range(FINISH_ATTEMPTS):
            try:
                return self.client.request("POST", "/file/upload/finish", body={
                    "obj_key": pre["obj_key"], "task_id": pre["task_id"]}) or {}
            except QuarkError as e:
                # 15000 complete_upload_lock_timeout：服务端偶发的加锁超时
                if e.code != 15000 or attempt == FINISH_ATTEMPTS - 1:
                    raise
                time.sleep(2 ** attempt)

    def upload(self, path, pdir_fid="0", name=None, progress=None):
        """上传单个文件，中断后再次调用可续传。

        返回 {"fid", "instant", "resumed"}：instant 表示秒传，resumed 是续传时跳过的字节数。
        """
        path = Path(path).resolve()
        if not path.is_file():
            raise UploadError(f"不是普通文件：{path}")
        name = name or path.name
        state_file = self._state_file(path, pdir_fid, name)
        state = self._load(state_file, path)
        if state:
            try:
                return self._transfer(path, state, state_file, progress)
            except _Gone:
                state_file.unlink(missing_ok=True)  # 服务端的上传任务已失效，从头开始
        state = self._start(path, pdir_fid, name)
        if "fid" in state:
            if progress:
                progress(state["size"], state["size"])
            return {"fid": state["fid"], "instant": True, "resumed": 0}
        write_private_json(state_file, state)
        try:
            return self._transfer(path, state, state_file, progress)
        except _Gone:
            state_file.unlink(missing_ok=True)
            raise UploadError("服务端的上传任务失效，请重新上传") from None

    # ---- 续传状态 ----

    def _state_file(self, path, pdir_fid, name):
        # 与 Cookie 放在一起，不同账号的 Cookie 文件互不影响
        cookie = self.client.cookie_file
        key = hashlib.sha256("\0".join([cookie.name, str(path), pdir_fid, name]).encode()).hexdigest()
        return cookie.parent / "uploads" / f"{key[:32]}.json"

    @staticmethod
    def _load(state_file, path):
        for old in state_file.parent.glob("*.json"):
            if time.time() - old.stat().st_mtime > STATE_DAYS * 86400:
                old.unlink(missing_ok=True)
        try:
            state = json.loads(state_file.read_text(encoding="utf-8"))
            st = path.stat()
            if (state["size"], state["mtime_ns"]) == (st.st_size, st.st_mtime_ns) and state["pre"]:
                return state
        except (OSError, ValueError, KeyError, TypeError):
            pass
        return None

    def _start(self, path, pdir_fid, name):
        """申请上传任务并尝试秒传；秒传成功时返回的字典含 fid。"""
        st = path.stat()
        md5, sha1 = hash_file(path)
        mime = mimetypes.guess_type(path.name)[0] or "application/octet-stream"
        j = self.client.request("POST", "/file/upload/pre", full=True, body={
            "ccp_hash_update": True, "dir_name": "", "file_name": name, "format_type": mime,
            "l_created_at": int(time.time() * 1000), "l_updated_at": int(st.st_mtime * 1000),
            "pdir_fid": pdir_fid, "size": st.st_size})
        pre = j["data"]
        h = self.client.request("POST", "/file/update/hash", body={
            "task_id": pre["task_id"], "md5": md5, "sha1": sha1}) or {}
        if pre.get("finish") or h.get("finish"):
            return {"fid": h.get("fid") or pre.get("fid"), "size": st.st_size}
        return {"path": str(path), "size": st.st_size, "mtime_ns": st.st_mtime_ns, "mime": mime,
                "part_size": j["metadata"]["part_size"], "etags": [],
                "pre": {k: pre.get(k) for k in PRE_FIELDS}}

    # ---- 传输 ----

    def _transfer(self, path, state, state_file, progress):
        pre, size, etags = state["pre"], state["size"], state["etags"]
        done = resumed = min(len(etags) * state["part_size"], size)
        if progress and done:
            progress(done, size)
        with open(path, "rb") as f:
            f.seek(done)
            while done < size or not etags:  # 空文件也要传一个空分片
                data = f.read(state["part_size"])
                if not data and size:
                    break
                on_sent = (lambda n, base=done: progress(base + n, size)) if progress else None
                etags.append(self._put_part(pre, state["mime"], len(etags) + 1, data, on_sent))
                done += len(data)
                write_private_json(state_file, state)
        st = path.stat()
        if done != size or (st.st_size, st.st_mtime_ns) != (size, state["mtime_ns"]):
            state_file.unlink(missing_ok=True)
            raise UploadError("上传过程中本地文件发生变化，已放弃")
        try:
            self._commit(pre, etags)
        except _Gone:
            # 可能上次已经合并成功、只是没来得及收尾，下面的 finish 会给出结论
            try:
                r = self._finish(pre)
            except NotLoggedIn:
                raise
            except QuarkError:
                raise _Gone from None
        else:
            r = self._finish(pre)
        state_file.unlink(missing_ok=True)
        return {"fid": r.get("fid") or pre.get("fid"), "instant": False, "resumed": resumed}
