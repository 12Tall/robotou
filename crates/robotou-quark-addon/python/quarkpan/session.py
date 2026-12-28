"""HTTP 会话与 Cookie 持久化。"""
import json
import os
import tempfile
from pathlib import Path

import requests
from requests.adapters import HTTPAdapter
from urllib3.util.retry import Retry

# 下载接口会检查 UA，需要使用夸克客户端的 UA
USER_AGENT = (
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) "
    "quark-cloud-drive/3.14.2 Chrome/112.0.5615.165 Electron/24.1.3.8 Safari/537.36 "
    "Channel/pckk_other_ch"
)
REFERER = "https://pan.quark.cn/"


def default_cookie_file():
    base = os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config"
    return Path(base) / "quarkpan" / "cookies.json"


def new_session():
    s = requests.Session()
    s.headers.update({
        "User-Agent": USER_AGENT,
        "Referer": REFERER,
        "Accept": "application/json, text/plain, */*",
    })
    # 只自动重试 GET，避免重复提交写操作
    retry = Retry(total=3, backoff_factor=0.5, status_forcelist=(502, 503, 504),
                  allowed_methods=("GET",), raise_on_status=False)
    s.mount("https://", HTTPAdapter(max_retries=retry))
    return s


def dump_cookies(jar):
    return [{"name": c.name, "value": c.value, "domain": c.domain, "path": c.path,
             "expires": c.expires, "secure": c.secure} for c in jar]


def write_private_json(path, data):
    """原子写入，文件权限 0600。"""
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    # mkstemp 创建的文件权限就是 0600
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=".tmp-")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(data, f, ensure_ascii=False, indent=1)
        os.replace(tmp, path)
    except BaseException:
        if os.path.exists(tmp):
            os.unlink(tmp)
        raise


def save_cookies(jar, path):
    write_private_json(path, dump_cookies(jar))


def load_cookies(jar, path):
    path = Path(path)
    if not path.exists():
        return False
    for c in json.loads(path.read_text(encoding="utf-8")):
        jar.set(c["name"], c["value"], domain=c["domain"], path=c["path"],
                expires=c["expires"], secure=c["secure"])
    return True
