"""网盘接口。"""
import re
import secrets
import time
from pathlib import Path

from .auth import ACCOUNT_URL, QRLogin
from .download import Downloader
from .errors import NotLoggedIn, QuarkError
from .names import decode_name
from .session import default_cookie_file, dump_cookies, load_cookies, new_session, save_cookies
from .upload import Uploader

API = "https://drive-pc.quark.cn/1/clouddrive"
COMMON = {"pr": "ucpro", "fr": "pc", "uc_param_str": ""}
ROOT = "0"
TASK_DONE, TASK_FAILED = 2, 3
EXPIRE = {"forever": 1, "1d": 2, "7d": 3, "30d": 4, "60d": 5, "100d": 6, "180d": 7}


def parse_share_url(url):
    """返回 (pwd_id, passcode)，也接受裸 pwd_id。"""
    m = re.search(r"/s/(\w+)", url) or re.fullmatch(r"(\w+)", url.strip())
    if not m:
        raise ValueError(f"无法识别的分享链接：{url}")
    code = re.search(r"[?&]pwd=(\w+)", url)
    return m.group(1), code.group(1) if code else ""


class QuarkClient:
    def __init__(self, cookie_file=None, session=None):
        self.cookie_file = Path(cookie_file) if cookie_file else default_cookie_file()
        self.session = session or new_session()
        load_cookies(self.session.cookies, self.cookie_file)
        self._saved_cookies = dump_cookies(self.session.cookies)

    # ---- 登录 ----

    def login(self, show, timeout=300):
        """扫码登录。成功后才替换并保存 Cookie，失败不影响原登录态。"""
        fresh = new_session()
        info = QRLogin(fresh).run(show, timeout=timeout)
        self.session = fresh
        self.request("GET", "/config")  # 验证登录态，同时取得 __puus
        self.save()
        return info

    def logout(self):
        """只清除本地 Cookie。"""
        self.session.cookies.clear()
        self.cookie_file.unlink(missing_ok=True)
        self._saved_cookies = []

    def save(self):
        save_cookies(self.session.cookies, self.cookie_file)
        self._saved_cookies = dump_cookies(self.session.cookies)

    # ---- 基础请求 ----

    def request(self, method, path, params=None, body=None, full=False):
        r = self.session.request(method, API + path, params={**COMMON, **(params or {})},
                                 json=body, timeout=30)
        try:
            j = r.json()
        except ValueError:
            raise QuarkError(r.status_code, "接口返回了非 JSON 内容") from None
        code = j.get("code")
        if r.status_code == 401 or code == 31001:
            raise NotLoggedIn(code, "未登录或登录已失效，请重新扫码登录")
        if code == 23008:
            raise QuarkError(code, "目标位置已存在同名文件或目录")
        if code != 0:
            raise QuarkError(code, j.get("message") or f"HTTP {r.status_code}")
        # 保活也可能更新其他 Cookie 或只延长有效期。首次保存仍由扫码确认触发。
        if dump_cookies(self.session.cookies) != self._saved_cookies and self.cookie_file.exists():
            self.save()
        return j if full else j.get("data")

    def _pages(self, path, params, size=100):
        page, seen = 1, 0
        while True:
            j = self.request("GET", path, {**params, "_page": page, "_size": size,
                                           "_fetch_total": 1}, full=True)
            items = (j.get("data") or {}).get("list") or []
            for f in items:
                f["file_name"] = decode_name(f.get("file_name", ""))
                yield f
            seen += len(items)
            if not items or seen >= (j.get("metadata") or {}).get("_total", 0):
                return
            page += 1

    # ---- 账号 ----

    def account(self):
        j = self.session.get(ACCOUNT_URL, params={"fr": "pc", "platform": "pc"}, timeout=20).json()
        if not j.get("data"):
            raise NotLoggedIn(j.get("code"), "未登录或登录已失效，请重新扫码登录")
        return j["data"]

    def member(self):
        return self.request("GET", "/member", {"fetch_subscribe": "false", "_ch": "home",
                                               "fetch_identity": "false"})

    # ---- 文件 ----

    def resolve(self, target):
        """路径（以 / 开头）转 fid，其它值视为 fid 原样返回。"""
        if not target.startswith("/"):
            return target
        path = re.sub(r"/+", "/", target).rstrip("/")
        if not path:
            return ROOT
        for item in self.request("POST", "/file/info/path_list",
                                 body={"file_path": [path], "namespace": "0"}) or []:
            if item.get("file_path") == path:
                return item["fid"]
        # 服务端的路径索引有延迟，刚移动或改名的文件可能查不到，改为逐级列目录
        fid = ROOT
        for name in path.strip("/").split("/"):
            fid = next((f["fid"] for f in self.list(fid) if f["file_name"] == name), None)
            if fid is None:
                raise QuarkError("not_found", f"路径不存在：{path}")
        return fid

    def list(self, pdir_fid=ROOT, sort="file_type:asc,updated_at:desc"):
        return self._pages("/file/sort", {
            "pdir_fid": pdir_fid, "_fetch_sub_dirs": 0, "_sort": sort,
            "fetch_all_file": 1, "fetch_risk_file_name": 1})

    def search(self, keyword):
        return self._pages("/file/search", {"q": keyword, "_is_hl": 0,
                                            "_sort": "file_type:asc,updated_at:desc"})

    def info(self, fid):
        f = self.request("GET", "/file/info", {"fid": fid, "_fetch_full_path": 1})
        f["file_name"] = decode_name(f.get("file_name", ""))
        return f

    def mkdir(self, name, pdir_fid=ROOT):
        return self.request("POST", "/file", body={
            "pdir_fid": pdir_fid, "file_name": name, "dir_path": "", "dir_init_lock": False})["fid"]

    def rename(self, fid, name):
        self.request("POST", "/file/rename", body={"fid": fid, "file_name": name})

    def move(self, fids, to_pdir_fid):
        self._run_task(self.request("POST", "/file/move", body={
            "action_type": 1, "to_pdir_fid": to_pdir_fid, "filelist": fids, "exclude_fids": []}))

    def delete(self, fids):
        self._run_task(self.request("POST", "/file/delete", body={
            "action_type": 2, "filelist": fids, "exclude_fids": []}))

    # ---- 任务 ----

    def _run_task(self, data):
        """响应带 task_id 且未完成时，等待任务结束。"""
        if data and data.get("task_id") and not data.get("finish"):
            return self.wait_task(data["task_id"])
        return data

    def wait_task(self, task_id, timeout=300, interval=0.5):
        deadline, n = time.monotonic() + timeout, 0
        while time.monotonic() < deadline:
            t = self.request("GET", "/task", {"task_id": task_id, "retry_index": n})
            if t.get("status") == TASK_DONE:
                return t
            if t.get("status") == TASK_FAILED:
                raise QuarkError("task_failed", t.get("message") or f"任务失败：{task_id}")
            n += 1
            time.sleep(interval)
        raise QuarkError("task_timeout", f"任务未在 {timeout} 秒内完成：{task_id}")

    # ---- 下载 ----

    def download_url(self, fid):
        items = self.request("POST", "/file/download", body={"fids": [fid]})
        if not items:
            raise QuarkError("not_found", "没有可下载的文件（目录不能直接下载）")
        return items[0]

    def download(self, fid, dest=".", progress=None, overwrite=False):
        """下载到 dest（目录或文件路径），返回最终路径。中断后可续传。"""
        return Downloader(self).download(fid, dest, progress, overwrite)

    # ---- 上传 ----

    def upload(self, path, pdir_fid=ROOT, name=None, progress=None):
        """上传单个文件，中断后再次调用可续传，返回 {"fid", "instant", "resumed"}。"""
        return Uploader(self).upload(path, pdir_fid, name, progress)

    # ---- 分享 ----

    def share_token(self, pwd_id, passcode=""):
        return self.request("POST", "/share/sharepage/token",
                            body={"pwd_id": pwd_id, "passcode": passcode})["stoken"]

    def share_list(self, pwd_id, stoken, pdir_fid=ROOT):
        return self._pages("/share/sharepage/detail", {
            "ver": 2, "pwd_id": pwd_id, "stoken": stoken, "pdir_fid": pdir_fid, "force": 0,
            "_fetch_banner": 0, "_fetch_share": 0, "_sort": "file_type:asc,updated_at:desc"},
            size=50)

    def share_save(self, url, to_pdir_fid=ROOT, passcode="", fids=None, pdir_fid=ROOT):
        """转存分享中 pdir_fid 目录下的全部或指定文件，返回完成的任务。"""
        pwd_id, code = parse_share_url(url)
        stoken = self.share_token(pwd_id, passcode or code)
        items = [*self.share_list(pwd_id, stoken, pdir_fid)]
        if fids is not None:
            missing = set(fids) - {f["fid"] for f in items}
            if missing:
                raise QuarkError("not_found", f"该分享目录中没有：{', '.join(sorted(missing))}")
            items = [f for f in items if f["fid"] in set(fids)]
        if not items:
            raise QuarkError("empty", "没有可转存的文件")
        return self._run_task(self.request("POST", "/share/sharepage/save", body={
            "fid_list": [f["fid"] for f in items],
            "fid_token_list": [f["share_fid_token"] for f in items],
            "to_pdir_fid": to_pdir_fid, "pwd_id": pwd_id, "stoken": stoken,
            "pdir_fid": pdir_fid, "scene": "link"}))

    def share_create(self, fids, title, expire="7d", private=True, passcode=""):
        """创建分享，返回含 share_id、share_url、passcode 的字典。私密分享默认随机提取码。"""
        body = {"fid_list": fids, "title": title, "url_type": 2 if private else 1,
                "expired_type": EXPIRE[expire]}
        if private:
            alphabet = "abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789"
            body["passcode"] = passcode or "".join(secrets.choice(alphabet) for _ in range(4))
        task = self._run_task(self.request("POST", "/share", body=body))
        share_id = task.get("share_id")
        if not share_id:
            raise QuarkError("share_failed", "分享任务完成但没有返回 share_id")
        return {"share_id": share_id,
                **self.request("POST", "/share/password", body={"share_id": share_id})}

    def share_mine(self):
        return self._pages("/share/mypage/detail", {
            "_order_field": "created_at", "_order_type": "desc"}, size=50)

    def share_delete(self, share_ids):
        """取消分享，不影响网盘里的文件。"""
        self.request("POST", "/share/delete", body={"share_ids": share_ids})
