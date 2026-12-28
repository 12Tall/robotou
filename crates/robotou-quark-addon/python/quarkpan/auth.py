"""扫码登录，流程与 pan.quark.cn 网页端一致。"""
import time
from urllib.parse import urlencode

import requests

TOKEN_URL = "https://uop.quark.cn/cas/ajax/getTokenForQrcodeLogin"
TICKET_URL = "https://uop.quark.cn/cas/ajax/getServiceTicketByQrcodeToken"
SCAN_URL = "https://su.quark.cn/4_eMHBJ"
ACCOUNT_URL = "https://pan.quark.cn/account/info"
CLIENT_ID = "532"

OK = 2000000
WAITING = 50004001   # 尚未扫码或未确认
EXPIRED = 50004002   # 二维码过期


class LoginError(Exception):
    pass


class LoginTimeout(LoginError):
    pass


class QRExpired(LoginError):
    pass


class QRLogin:
    """分步接口：create() 取二维码内容，poll() 查询一次，exchange() 换登录 Cookie。"""

    def __init__(self, session):
        self.session = session
        self.token = None

    def _get(self, url, params):
        r = self.session.get(url, params=params, timeout=20)
        try:
            return r.json()
        except ValueError:
            raise LoginError(f"登录接口返回了非 JSON 内容（HTTP {r.status_code}）") from None

    def create(self):
        """申请二维码，返回应编码进二维码的 URL。"""
        j = self._get(TOKEN_URL, {"client_id": CLIENT_ID, "v": "1.2"})
        token = ((j.get("data") or {}).get("members") or {}).get("token")
        if j.get("status") != OK or not token:
            raise LoginError(f"获取二维码失败：{j.get('status')} {j.get('message')}")
        self.token = token
        return SCAN_URL + "?" + urlencode({
            "token": token, "client_id": CLIENT_ID, "ssb": "weblogin", "uc_param_str": "",
            "uc_biz_str": "S:custom|OPT:SAREA@0|OPT:IMMERSIVE@1|OPT:BACK_BTN_STYLE@0",
        })

    def poll(self):
        """已确认时返回 service ticket，仍在等待时返回 None，过期抛 QRExpired。"""
        j = self._get(TICKET_URL, {"client_id": CLIENT_ID, "v": "1.2", "token": self.token})
        status = j.get("status")
        if status == OK:
            ticket = ((j.get("data") or {}).get("members") or {}).get("service_ticket")
            if not ticket:
                raise LoginError("登录成功但未返回 service_ticket")
            return ticket
        if status == WAITING:
            return None
        if status == EXPIRED:
            raise QRExpired("二维码已过期")
        raise LoginError(f"扫码登录失败：{status} {j.get('message')}")

    def exchange(self, ticket):
        """用 ticket 换取 Cookie（写入 session），返回账号信息。"""
        j = self._get(ACCOUNT_URL, {"st": ticket, "lw": "scan"})
        if not j.get("success"):
            raise LoginError(f"换取登录态失败：{j.get('code')} {j.get('msg')}")
        return j.get("data") or {}

    def run(self, show, timeout=300, interval=2):
        """完整流程。show(url) 负责展示二维码；过期会自动换新码并再次调用 show。"""
        deadline = time.monotonic() + timeout
        show(self.create())
        while time.monotonic() < deadline:
            time.sleep(interval)
            try:
                ticket = self.poll()
            except QRExpired:
                show(self.create())
                continue
            except (requests.ConnectionError, requests.Timeout):
                continue  # 短暂断网，继续等
            if ticket:
                return self.exchange(ticket)
        raise LoginTimeout(f"{timeout} 秒内未完成扫码")
