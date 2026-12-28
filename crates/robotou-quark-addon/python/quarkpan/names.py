"""文件名处理。"""
import re

# 服务端只转义这四个字符，& 原样返回；不能用 html.unescape，否则 a&copy.txt 会变成 a©.txt
_ESCAPED = {"&#39;": "'", "&quot;": '"', "&lt;": "<", "&gt;": ">"}


def decode_name(name):
    return re.sub("|".join(_ESCAPED), lambda m: _ESCAPED[m.group()], name)


def local_name(name):
    """远端文件名转为安全的本地文件名：去掉路径含义，无效时返回 None。"""
    name = re.sub(r"[/\\\0]", "_", decode_name(name))
    return None if name in ("", ".", "..") else name
