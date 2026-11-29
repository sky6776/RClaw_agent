#!/usr/bin/env python3
"""从 ZCode 客户端本机凭据库提取金融 MCP 网关的两个鉴权令牌。

背景:rclaw.toml 的 [mcp.servers.*.headers] 需要
  Authorization            = Bearer <ZCode JWT>
  X-Bigmodel-Authorization = Bearer <bigmodel OAuth access token>
两个令牌由服务器签发、随 ZCode 客户端登录态轮换;本脚本从客户端的加密凭据文件
(~/.zcode/v2/credentials.json)解密出**当前有效值**,解决"过期需重新提取"的问题
——客户端刷新登录态后重跑本脚本即可。

凭据格式(以 ZCode 客户端 zcode.cjs 的实现为准,2026-11 起):
- 历史 v1: `enc:v1:base64url(nonce).base64url(tag).base64url(ct)`,
  AES-256-GCM, 密钥 = sha256(秘密);秘密 = 环境变量 ZCODE_CREDENTIAL_SECRET(若设置),
  否则回退字符串 zcode-credential-fallback:{platform}:{homedir}:{username}。
- 当前 v2: `enc:v2:<source>:<fp>:base64url(nonce).base64url(tag).base64url(ct)`,
  source = `os`(系统钥匙串) / `env`(环境变量),fp = sha256(key) 前 24 位 hex。
  - source=os:32 字节随机密钥的 base64url 存在系统钥匙串(Windows 凭据管理器,
    target = `sha256(凭据文件绝对路径).hex() + ".ZCode Credential Encryption"`);
    钥匙串不可用时客户端回退到凭据文件同目录的 `credential-secret` 文件。
  - source=env:key = sha256(ZCODE_CREDENTIAL_SECRET),兼容
    ZCODE_CREDENTIAL_SECRET_FILE 指向的密钥文件。

用法:
  python scripts/zcode_tokens.py                 # 提取并脱敏显示(默认)
  python scripts/zcode_tokens.py --print         # 明文打印(自行重定向,勿贴聊天)
  python scripts/zcode_tokens.py --probe         # 提取后实测网关 initialize + 真实工具调用(余额/设备限制在此暴露)
  python scripts/zcode_tokens.py --write PATH    # 就地更新 rclaw.toml 的两组 headers(注释保真)
  python scripts/zcode_tokens.py --snapshot PATH # 导出可直接粘贴的 [mcp.servers.*] TOML 片段到 PATH

安全:令牌是登录凭据。默认只显示前 6 位;--write / --snapshot 写出的是明文,目标文件
必须放在不入库的位置(本仓库示例:docs/zhipu-mcp-credentials.toml 已加入 .gitignore)。
"""
from __future__ import annotations

import argparse
import base64
import datetime as _dt
import hashlib
import json
import os
import re
import secrets
import subprocess
import sys
import tempfile

from cryptography.hazmat.primitives.ciphers.aead import AESGCM

CREDENTIALS = os.path.expanduser("~/.zcode/v2/credentials.json")
GATEWAY = "https://zcode.z.ai/api/v1/mcp/server/finance_hexin_stock"

# 与 rclaw.toml.example 的 ZCode 金融 MCP 清单同源;--snapshot 按这份表生成片段。
OFFICIAL_MCP_SERVERS: list[tuple[str, str]] = [
    ("hexin-stock", "https://zcode.z.ai/api/v1/mcp/server/finance_hexin_stock"),
    ("hexin-index", "https://zcode.z.ai/api/v1/mcp/server/finance_hexin_index"),
    ("finance-search", "https://zcode.z.ai/api/v1/mcp/server/finance_search"),
    ("wind-stock", "https://zcode.z.ai/api/v1/mcp/server/finance_wind_stock"),
    ("wind-docs", "https://zcode.z.ai/api/v1/mcp/server/finance_wind_docs"),
    ("wind-index", "https://zcode.z.ai/api/v1/mcp/server/finance_wind_index"),
    ("wind-economic", "https://zcode.z.ai/api/v1/mcp/server/finance_wind_economic"),
    ("hexin-fund", "https://zcode.z.ai/api/v1/mcp/server/finance_hexin_fund"),
    ("wind-fund", "https://zcode.z.ai/api/v1/mcp/server/finance_wind_fund"),
]

# ZCode 客户端把 v2 密钥存进系统钥匙串时使用的服务名(Windows 上 target 前后缀)。
KEYRING_SERVICE = "ZCode Credential Encryption"


def _b64url_decode(value: str) -> bytes:
    return base64.urlsafe_b64decode(value + "=" * (-len(value) % 4))


def _secret() -> str:
    env = os.environ.get("ZCODE_CREDENTIAL_SECRET")
    if env:
        return env
    return f"zcode-credential-fallback:{sys.platform}:{os.path.expanduser('~')}:{os.environ.get('USERNAME', os.environ.get('USER', ''))}"


def _keyring_password(credentials_path: str) -> str | None:
    """读取系统钥匙串里该凭据文件的 v2 密钥(base64url 文本)。

    Windows:凭据管理器 generic 凭据,target = `<sha256(绝对路径).hex>.ZCode Credential Encryption`,
    blob 为 UTF-16LE 文本。其它平台返回 None(由 credential-secret 文件兜底)。
    """
    if sys.platform != "win32":
        return None
    import ctypes
    import ctypes.wintypes as wt

    class CredentialW(ctypes.Structure):
        _fields_ = [
            ("Flags", wt.DWORD),
            ("Type", wt.DWORD),
            ("TargetName", wt.LPWSTR),
            ("Comment", wt.LPWSTR),
            ("LastWritten", wt.FILETIME),
            ("CredentialBlobSize", wt.DWORD),
            ("CredentialBlob", ctypes.POINTER(ctypes.c_ubyte)),
            ("Persist", wt.DWORD),
            ("AttributeCount", wt.DWORD),
            ("Attributes", ctypes.c_void_p),
            ("TargetAlias", wt.LPWSTR),
            ("UserName", wt.LPWSTR),
        ]

    advapi = ctypes.WinDLL("advapi32", use_last_error=True)
    advapi.CredReadW.argtypes = [
        wt.LPCWSTR,
        wt.DWORD,
        wt.DWORD,
        ctypes.POINTER(ctypes.POINTER(CredentialW)),
    ]
    advapi.CredReadW.restype = wt.BOOL
    advapi.CredFree.argtypes = [ctypes.c_void_p]

    account = hashlib.sha256(os.path.abspath(credentials_path).encode()).hexdigest()
    target = f"{account}.{KEYRING_SERVICE}"
    cred = ctypes.POINTER(CredentialW)()
    if not advapi.CredReadW(target, 1, 0, ctypes.byref(cred)):
        return None
    try:
        size = cred.contents.CredentialBlobSize
        raw = bytes(cred.contents.CredentialBlob[:size])
    finally:
        advapi.CredFree(cred)
    # keyring-rs 在 Windows 上按 UTF-16LE 存密码;兼容纯 ASCII 的历史形态。
    for encoding in ("utf-16-le", "utf-8"):
        try:
            text = raw.decode(encoding).strip("\x00").strip()
        except UnicodeDecodeError:
            continue
        # 只认 base64url 形态的密钥(32 字节 → 43 个字符):解错编码得到的乱码会被
        # 这里挡掉并继续试下一种,而不是把乱码当密钥去解密。
        if text and re.fullmatch(r"[A-Za-z0-9_-]{43}", text):
            return text
    return None


def _v2_key(source: str, credentials_path: str) -> bytes:
    """按 v2 的 source 解析 AES-256 密钥(32 字节)。"""
    if source == "env":
        secret = os.environ.get("ZCODE_CREDENTIAL_SECRET")
        if not secret:
            secret_file = os.environ.get("ZCODE_CREDENTIAL_SECRET_FILE")
            if secret_file:
                with open(secret_file, encoding="utf-8") as f:
                    secret = f.read().strip()
        if not secret:
            raise SystemExit(
                "凭据使用 enc:v2:env: 形态,但未设置 ZCODE_CREDENTIAL_SECRET / ZCODE_CREDENTIAL_SECRET_FILE"
            )
        return hashlib.sha256(secret.encode()).digest()
    if source != "os":
        raise SystemExit(f"未知的 enc:v2 source:{source}")

    secret_text = _keyring_password(credentials_path)
    if secret_text is None:
        # 客户端在钥匙串不可用时的回退:同目录 credential-secret 文件(内容为 base64url 密钥)。
        fallback = os.path.join(os.path.dirname(os.path.abspath(credentials_path)), "credential-secret")
        try:
            with open(fallback, encoding="utf-8") as f:
                secret_text = f.read().strip()
        except OSError:
            secret_text = None
    if not secret_text:
        raise SystemExit(
            "无法读取 v2 密钥:系统钥匙串未命中,且没有 credential-secret 回退文件。"
            "请确认 ZCode 客户端已登录,或设置 ZCODE_CREDENTIAL_SECRET。"
        )
    key = _b64url_decode(secret_text)
    if len(key) != 32:
        raise SystemExit(f"v2 密钥长度非法:{len(key)} 字节(应为 32)")
    return key


def decrypt_value(field_value: str, credentials_path: str) -> str:
    """解密凭据字段(兼容明文 / enc:v1 / enc:v2)。"""
    if field_value.startswith("enc:v2:"):
        parts = field_value[len("enc:v2:"):].split(":")
        if len(parts) != 3 or not all(parts):
            raise SystemExit("enc:v2 凭据格式非法(应为 enc:v2:<source>:<fp>:<payload>)")
        source, fingerprint, payload = parts
        key = _v2_key(source, credentials_path)
        actual = hashlib.sha256(key).hexdigest()[:24]
        if actual != fingerprint:
            raise SystemExit(
                "v2 密钥指纹不匹配:钥匙串/回退文件里的密钥与凭据不是同一把"
                f"(期望 {fingerprint},实际 {actual})"
            )
        chunks = payload.split(".")
        if len(chunks) != 3:
            raise SystemExit("enc:v2 payload 非法(应为 nonce.tag.ct)")
        nonce, tag, ct = (_b64url_decode(c) for c in chunks)
        try:
            return AESGCM(key).decrypt(nonce, ct + tag, None).decode("utf-8")
        except Exception as exc:  # noqa: BLE001 — 解密失败等价于密钥不对
            raise SystemExit(f"v2 解密失败:{exc}") from exc
    if field_value.startswith("enc:v1:"):
        nonce_b64, tag_b64, ct_b64 = field_value[len("enc:v1:"):].split(".")
        key = hashlib.sha256(_secret().encode()).digest()
        return AESGCM(key).decrypt(
            _b64url_decode(nonce_b64), _b64url_decode(ct_b64) + _b64url_decode(tag_b64), None
        ).decode("utf-8")
    if field_value.startswith("enc:"):
        raise SystemExit(f"未知的凭据加密格式:{field_value[:12]}…")
    return field_value  # 未加密存储的历史形态


def load_tokens() -> tuple[str, str]:
    if not os.path.exists(CREDENTIALS):
        raise SystemExit(f"未找到 ZCode 凭据文件:{CREDENTIALS}")
    with open(CREDENTIALS, encoding="utf-8") as f:
        creds = json.load(f)
    jwt = creds.get("zcodejwttoken")
    bm = creds.get("oauth:bigmodel:access_token")
    if not jwt or not bm:
        raise SystemExit("凭据文件缺少 zcodejwttoken 或 oauth:bigmodel:access_token(未登录?)")
    return decrypt_value(jwt, CREDENTIALS), decrypt_value(bm, CREDENTIALS)


_JWT_RE = re.compile(r"eyJ[A-Za-z0-9_-]*\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+")


def _looks_like_jwt(token: str) -> bool:
    """严格校验:JWT 是 `eyJ` 开头的三段 base64url(非空段)。

    用来挡住「把密文 / 带引号或换行的脏值写进配置」——快照按字符串插值生成 TOML,
    脏值会直接产出非法 TOML,或把半截 token 发给网关。
    """
    return bool(_JWT_RE.fullmatch(token))


def probe(jwt: str, bm: str) -> str:
    import requests  # noqa: PLC0415

    headers = {
        "Authorization": f"Bearer {jwt}",
        "X-Bigmodel-Authorization": f"Bearer {bm}",
        "Content-Type": "application/json",
        "Accept": "application/json, text/event-stream",
    }

    def _post(payload: dict) -> requests.Response:
        return requests.post(GATEWAY, headers=headers, json=payload, timeout=30)

    resp = _post({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-03-26", "capabilities": {},
                   "clientInfo": {"name": "rclaw-token-check", "version": "0.0.1"}},
    })
    text = resp.text
    if '"result"' not in text or "serverInfo" not in text:
        if "no permission" in text:
            return "FAILED:网关返回 no permission——令牌与账号/套餐不匹配,确认 ZCode 登录态"
        if "coding plan is required" in text:
            return "FAILED:网关返回 coding plan is required——JWT 有效但 X-Bigmodel-Authorization 缺失/无效"
        return f"UNKNOWN:{text[:200]}"
    # initialize 通过≠配额可用:余额耗尽/设备超限只在真实工具调用时暴露(2026-09-04 实测),
    # 因此 probe 以一次最小工具调用为准,而不是只握手。
    resp = _post({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
        "name": "search_stocks", "arguments": {"domain": "stock", "query": "贵州茅台 最新价"}}})
    text = resp.text
    if '"isError":true' in text or '"isError": true' in text:
        if "余额不足" in text:
            return "FAILED:工具调用实测失败——网关返回「余额不足,请先充值」(数据源套餐额度耗尽,需充值)"
        if "Device exceed limit" in text or "-1303" in text:
            return "FAILED:工具调用实测失败——网关返回设备数超限([-1303] Device exceed limit),需在账号侧释放/绑定设备"
        m = re.search(r'"text":"(.{0,160})', text)
        return f"FAILED:工具调用实测失败:{m.group(1) if m else text[:160]}"
    if '"result"' in text:
        return "OK:initialize + 真实工具调用均通过,网关鉴权与配额可用"
    return f"UNKNOWN:{text[:200]}"


# 官方金融 MCP 的 URL 前缀：只有这类服务器才允许注入 ZCode 登录令牌。
OFFICIAL_URL_PREFIX = "https://zcode.z.ai/api/v1/mcp/server/"
_HEADER_FIELDS = ("Authorization", "X-Bigmodel-Authorization")

# 表段统一按「点路径 + 语义解码」判定（`[mcp.servers."\u0064emo"."\u0068eaders"]` 也合法）：
# 段名允许 bare / 双引号（含转义）/ 单引号，点两侧允许空白。用 `_section_segments` 切分，
# 再用 `_decode_toml_key` 解码后比较 mcp / servers / headers，避免把任何一段写死成字面量。
_QUOTED_OR_BARE = r'"(?:[^"\\]|\\.)*"|\'[^\']*\'|[A-Za-z0-9_\-]+'
# 内联表的 `headers = { … }` 前缀：`_HEADERS_KEY` 刻意**不带**捕获组——使用处自己包
# `(...)`，多一层捕获会把 `m.group(3)` 从 ` = ` 变成键名（曾把 headers 拼两遍）。
_HEADERS_KEY = _QUOTED_OR_BARE
# 键名可以是 bare / 双引号 / 单引号；带转义的双引号键（`"\u0041uthorization"`）语义上
# 就是 `Authorization`，因此命中与否按 `_decode_toml_key` 的解码结果判定，而不是原文比较。
# 注意这里**不能再套一层捕获组**：使用处自己包 `(...)`，多一层会让 `m.group(3)` 变成键名
# 而不是 ` = `（曾把键拼两遍）。
_KEY_TOKEN = r'"(?:[^"\\]|\\.)*"|\'[^\']*\'|[A-Za-z0-9_\-]+'
# 只锚定到值的开引号为止：值的闭合引号由 `_find_quoted_end` 引号感知扫描
# （双引号值允许 `\\.` 转义、单引号 literal 不允许），行尾（CRLF / 注释）原样保留。
# 第 4 组捕获原始引号（单/双），重建时复用：合法的 `'Bearer …'` 不被改写成双引号。
_AUTH_LINE_RE = re.compile(
    rf'^(\s*)({_KEY_TOKEN})(\s*=\s*)(["\'])Bearer '
)
# 内联表写法：`headers = { Authorization = "Bearer …", ... }`（server 表段内、单独一行）。
# 只锚定 `headers = {` 前缀：真正的闭合花括号由 `_inline_table_end` 按引号/转义扫描
# （header 值里出现 `}` —— 如 `"a}b"` —— 不算表结束），其后的行尾/注释原样接回。
_INLINE_HEADERS_RE = re.compile(rf'^(\s*)({_HEADERS_KEY})(\s*=\s*\{{)')
_INLINE_PAIR_RE = re.compile(r'^\s*("[^"]+"|\'[^\']+\'|[A-Za-z0-9_\-]+)\s*=\s*(.*?)\s*$')


def _inline_table_end(line: str, start: int) -> int | None:
    """从 `{` 之后（`start`）找配对的 `}`：跳过引号与转义里的花括号。找不到返回 None。"""
    quote: str | None = None
    escape = False
    for idx in range(start, len(line)):
        ch = line[idx]
        if quote:
            if escape:
                escape = False
            elif quote == '"' and ch == "\\":
                escape = True
            elif ch == quote:
                quote = None
        elif ch in "\"'":
            quote = ch
        elif ch == "}":
            return idx
    return None


_TOML_ESCAPE_RE = re.compile(r'\\(u[0-9A-Fa-f]{4}|U[0-9A-Fa-f]{8}|[btnfr"\\])')
_TOML_SIMPLE_ESCAPES = {
    "b": "\b",
    "t": "\t",
    "n": "\n",
    "f": "\f",
    "r": "\r",
    '"': '"',
    "\\": "\\",
}


def _decode_toml_basic(inner: str) -> str:
    """解码 TOML basic string 的转义（`\\uXXXX` / `\\UXXXXXXXX` / 常见单字符转义）。

    非法转义保持原样——写前的 TOML 解析会拦住非法文件，这里只需不为非法转义误造键名。
    """

    def repl(match: re.Match[str]) -> str:
        esc = match.group(1)
        if esc[0] in "uU":
            try:
                return chr(int(esc[1:], 16))
            except (ValueError, OverflowError):
                return match.group(0)
        return _TOML_SIMPLE_ESCAPES[esc]

    return _TOML_ESCAPE_RE.sub(repl, inner)


def _decode_toml_key(raw: str) -> str:
    """按键名的 TOML 语义解码，用于与 `Authorization` / `demo` / `headers` 等目标名比较。

    basic string（双引号）按 TOML 转义解码：`"\\u0041uthorization"`、
    `"\\U00000041uthorization"` 都会得到 `Authorization`；literal string（单引号）不处理
    转义；bare key 原样。
    """
    if len(raw) >= 2 and raw[0] == '"' and raw[-1] == '"':
        return _decode_toml_basic(raw[1:-1])
    if len(raw) >= 2 and raw[0] == "'" and raw[-1] == "'":
        return raw[1:-1]
    return raw


def _load_toml_bytes(data: bytes):
    """解析 TOML（3.11+ tomllib；3.10 用 tomli）。"""
    try:
        import tomllib as parser  # noqa: PLC0415
    except ImportError:  # pragma: no cover - 3.10 环境
        try:
            import tomli as parser  # noqa: PLC0415
        except ImportError as exc:  # pragma: no cover
            raise SystemExit("需要 Python 3.11+ 或安装 tomli 才能校验 TOML 语义") from exc
    try:
        # utf-8-sig：带 BOM 的合法 TOML 也能解析（tomllib 不认 BOM）。
        return parser.loads(data.decode("utf-8-sig"))
    except Exception as exc:  # noqa: BLE001 — 语法错误按「配置不可改」处理，不吐 traceback
        raise SystemExit(f"TOML 解析失败（原文件未改动）：{exc}") from exc


def _official_servers(doc) -> set[str]:
    servers = (((doc or {}).get("mcp") or {}).get("servers") or {})
    return {
        name
        for name, cfg in servers.items()
        if isinstance(cfg, dict) and str(cfg.get("url", "")).startswith(OFFICIAL_URL_PREFIX)
    }


def _strip_official_headers(doc, official: set[str]):
    """深拷贝并抹掉官方 server 的两个 header 值，用于「其余内容零变化」比对。"""
    import copy  # noqa: PLC0415

    stripped = copy.deepcopy(doc)
    servers = (((stripped or {}).get("mcp") or {}).get("servers") or {})
    for name in official:
        headers = (servers.get(name) or {}).get("headers")
        if isinstance(headers, dict):
            for field in _HEADER_FIELDS:
                headers.pop(field, None)
    return stripped


def _inline_table_spans(inner: str) -> list[tuple[int, int]] | None:
    """按顶层逗号切出各字段的原文区间（引号/转义里的逗号不切）。切分失败返回 None。

    返回区间而不是切好的字符串：重写时只替换两个鉴权值的原文区间，其他字段的空白/
    注释排版逐字保留（语义校验看不出空白差异，重建整表会把它们悄悄改掉）。
    """
    spans: list[tuple[int, int]] = []
    start = 0
    quote: str | None = None
    escape = False
    for idx, ch in enumerate(inner):
        if quote:
            if escape:
                escape = False
            elif ch == "\\" and quote == "\"":
                escape = True
            elif ch == quote:
                quote = None
        elif ch in ("\"", "'"):
            quote = ch
        elif ch == ",":
            spans.append((start, idx))
            start = idx + 1
    if quote:
        return None
    spans.append((start, len(inner)))
    return spans


def _rewrite_inline_headers(inner: str, jwt: str, bm: str) -> tuple[str, int] | None:
    """只替换内联 headers 表里两个 Bearer 值的原文区间；无法可靠切分时返回 None。"""
    spans = _inline_table_spans(inner)
    if spans is None:
        return None
    replacements: list[tuple[int, int, str]] = []
    replaced = 0
    for start, end in spans:
        part = inner[start:end]
        if not part.strip():
            continue
        m = _INLINE_PAIR_RE.match(part)
        if not m:
            return None
        key = _decode_toml_key(m.group(1))
        if key not in ("Authorization", "X-Bigmodel-Authorization"):
            continue
        raw_value = m.group(2)
        # 复用原始引号（单/双）：合法的 `'Bearer …'` 不被改写成双引号。非字符串值直接
        # 放弃改写（交给写前语义校验兜底）。
        quote = raw_value[:1]
        if quote not in ("\"", "'") or raw_value[-1:] != quote:
            return None
        token = jwt if key == "Authorization" else bm
        value = f"{quote}Bearer {token}{quote}"
        replaced += 1
        replacements.append((start + m.start(2), start + m.end(2), value))
    for start, end, value in reversed(replacements):
        inner = inner[:start] + value + inner[end:]
    return inner, replaced


def _find_quoted_end(text: str, start: int, quote: str) -> int | None:
    """从值的开引号之后（`start`）找同种未转义闭合引号的位置。

    双引号 basic string 支持 `\\` 转义（`\\"` 不算闭合）；单引号 literal 不处理转义。
    找不到返回 None（调用方放弃改写，交给写前语义校验兜底）。
    """
    idx = start
    while idx < len(text):
        ch = text[idx]
        if quote == '"' and ch == "\\":
            idx += 2
            continue
        if ch == quote:
            return idx
        idx += 1
    return None


def _section_segments(text: str) -> list[str] | None:
    """把表段内的点路径切成**已按 TOML 语义解码**的段名列表；无法可靠切分返回 None。

    引号感知：`.` 只在顶层切分；双引号里的转义不误判。`[mcp.servers."\u0064emo"]`
    解码为 `["mcp", "servers", "demo"]`。
    """
    parts: list[str] = []
    buf: list[str] = []
    quote: str | None = None
    escape = False
    for ch in text:
        if quote:
            buf.append(ch)
            if escape:
                escape = False
            elif quote == '"' and ch == "\\":
                escape = True
            elif ch == quote:
                quote = None
        elif ch in ("\"", "'"):
            quote = ch
            buf.append(ch)
        elif ch == ".":
            parts.append("".join(buf).strip())
            buf = []
        else:
            buf.append(ch)
    if quote:
        return None
    parts.append("".join(buf).strip())
    if any(not part for part in parts):
        return None
    return [_decode_toml_key(part) for part in parts]


def _section_body(line: str) -> str | None:
    """表头行 → 方括号内的路径文本（引号感知的闭括号定位）；不是普通表头返回 None。

    - `[mcp.servers."demo[1]".headers]`：引号里的 `]` 不算表头结束；
    - `[[mcp.servers.x]]`（数组表）与非表头行返回 None（调用方据此离开作用域）；
    - 闭括号后只允许空白或注释，否则按非表头处理。
    """
    stripped = line.lstrip()
    if not stripped.startswith("[") or stripped.startswith("[["):
        return None
    quote: str | None = None
    escape = False
    for idx in range(1, len(stripped)):
        ch = stripped[idx]
        if quote:
            if escape:
                escape = False
            elif quote == '"' and ch == "\\":
                escape = True
            elif ch == quote:
                quote = None
        elif ch in ("\"", "'"):
            quote = ch
        elif ch == "]":
            rest = stripped[idx + 1:].strip()
            if rest and not rest.startswith("#"):
                return None
            return stripped[1:idx]
    return None


def _scan_toml_line(line: str, state: str | None) -> tuple[str | None, bool]:
    """更新跨行字符串状态，返回 `(行末状态, 该行是否是多行字符串的内容行)`。

    多行 basic/literal string（`\"\"\"` / `'''`）里的文本可以包含看起来像表头或鉴权键的行：
    这些行必须原样跳过，不能参与改写（否则写前语义校验会因为「字符串内容被改」而中止）。
    同一行的普通字符串与 `#` 注释也按 TOML 语义跟踪，避免注释里的引号把状态带偏。
    """
    content_line = state in ('"""', "'''")
    idx = 0
    while idx < len(line):
        if state == '"""':
            # 多行 basic string 支持反斜杠转义（含 `\"""` 与行尾续行）：转义的字符
            # 不能当闭合三引号的一部分。
            ch = line[idx]
            if ch == "\\":
                idx += 2
                continue
            if line.startswith('"""', idx):
                state = None
                idx += 3
                continue
            idx += 1
            continue
        if state == "'''":
            # 多行 literal string 不处理转义。
            end = line.find("'''", idx)
            if end < 0:
                return state, content_line
            state = None
            idx = end + 3
            continue
        ch = line[idx]
        if state in ('"', "'"):
            if state == '"' and ch == "\\":
                idx += 2
                continue
            if ch == state:
                state = None
            idx += 1
            continue
        if ch == "#":
            break
        if line.startswith('"""', idx):
            state = '"""'
            idx += 3
            continue
        if line.startswith("'''", idx):
            state = "'''"
            idx += 3
            continue
        if ch == '"':
            state = '"'
        elif ch == "'":
            state = "'"
        idx += 1
    if state in ('"', "'"):
        # 单行字符串不跨行（非法 TOML 由写前解析兜底）。
        state = None
    return state, content_line


def _splice_auth_lines(
    lines: list[str], official: set[str], jwt: str, bm: str
) -> tuple[str, int]:
    """只在官方 server 的 headers 表段内替换两个 Bearer 值（其余文本逐字保留）。"""
    out: list[str] = []
    current: str | None = None
    in_headers = False
    replaced = 0
    multiline: str | None = None
    for line in lines:
        multiline, in_string_line = _scan_toml_line(line, multiline)
        if in_string_line:
            # 多行字符串的内容行：里面可能有看起来像表头/鉴权键的文本，原样跳过。
            out.append(line)
            continue
        body = _section_body(line)
        if body is not None:
            segments = _section_segments(body)
            if (
                segments is not None
                and len(segments) >= 2
                and segments[0] == "mcp"
                and segments[1] == "servers"
            ):
                if len(segments) == 3:
                    current, in_headers = segments[2], False
                elif len(segments) == 4 and segments[3] == "headers":
                    current, in_headers = segments[2], True
                else:
                    # `mcp.servers` 本身的表头、或 server 下的其它子表（env 等）：
                    # 都离开 headers 作用域，别把它们的键当鉴权值。
                    current, in_headers = None, False
            else:
                # 其它表段：离开当前 server 作用域（env 等子表里的 url 不得覆盖 server url）。
                current, in_headers = None, False
            out.append(line)
            continue
        if line.lstrip().startswith("["):
            # `[[array]]` 等无法按单表解析的表段：同样离开作用域。
            current, in_headers = None, False
            out.append(line)
            continue
        if in_headers and current in official:
            m = _AUTH_LINE_RE.match(line)
            if m:
                key = _decode_toml_key(m.group(2))
                if key in ("Authorization", "X-Bigmodel-Authorization"):
                    quote = m.group(4)
                    # 值的闭合引号引号感知扫描（值里可含另一种引号 / 转义的同种引号）。
                    end = _find_quoted_end(line, m.end(), quote)
                    if end is not None:
                        value = jwt if key == "Authorization" else bm
                        rest = line[end + 1:]  # 闭合引号之后（换行 / 行尾注释）原样接回
                        out.append(
                            f"{m.group(1)}{m.group(2)}{m.group(3)}{quote}Bearer {value}{quote}{rest}"
                        )
                        replaced += 1
                        continue
        if not in_headers and current in official:
            # 内联表写法：`headers = { Authorization = "Bearer …", … }`。只认键名语义上
            # 等于 `headers` 的那一行——`env = { Authorization = … }` 之类的同名字段不能动。
            m = _INLINE_HEADERS_RE.match(line)
            if m and _decode_toml_key(m.group(2)) == "headers":
                end = _inline_table_end(line, m.end())
                if end is not None:
                    rewritten = _rewrite_inline_headers(line[m.end():end], jwt, bm)
                    if rewritten is not None:
                        inner, count = rewritten
                        rest = line[end + 1:]  # 闭合花括号之后（换行 / 行尾注释）原样接回
                        out.append(f"{m.group(1)}{m.group(2)}{m.group(3)}{inner}}}" + rest)
                        replaced += count
                        continue
        out.append(line)
    return "".join(out), replaced


def _current_windows_sid() -> str:
    """当前进程用户的 SID（用 SID 授权/校验，避免账号名子串或空格带来的误判）。"""
    script = "[System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value"
    result = subprocess.run(
        ["powershell", "-NoProfile", "-Command", script], capture_output=True, text=True
    )
    sid = (result.stdout or "").strip()
    if result.returncode != 0 or not re.fullmatch(r"S-\d+(?:-\d+)+", sid):
        raise SystemExit("无法获取当前 Windows 用户 SID，拒绝写出含凭据的文件")
    return sid


def _windows_allow_sids(path: str) -> list[tuple[str, str]]:
    """读 DACL：(SID, AccessControlType) 列表。读取失败即中止。"""
    quoted = path.replace("'", "''")
    script = (
        "$ErrorActionPreference = 'Stop'; "
        f"$acl = Get-Acl -LiteralPath '{quoted}' -ErrorAction Stop; "
        "$acl.Access | ForEach-Object { "
        "$_.IdentityReference.Translate([System.Security.Principal.SecurityIdentifier]).Value "
        "+ '|' + $_.AccessControlType }"
    )
    result = subprocess.run(
        ["powershell", "-NoProfile", "-Command", script], capture_output=True, text=True
    )
    if result.returncode != 0:
        detail = (result.stderr or result.stdout or "").strip()
        raise SystemExit(f"读取凭据文件 ACL 失败（powershell 返回 {result.returncode}）：{detail}")
    entries: list[tuple[str, str]] = []
    for line in result.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        sid, _, kind = line.rpartition("|")
        if not sid or not kind:
            raise SystemExit(f"无法解析 ACL 条目：{line}")
        entries.append((sid.strip(), kind.strip()))
    return entries


def _verify_windows_acl(path: str, sid: str) -> None:
    """确认文件 DACL 只有当前 SID 的 Allow（空 / 缺 ACE / 其它主体都中止）。"""
    entries = _windows_allow_sids(path)
    if not entries:
        raise SystemExit("凭据文件 ACL 为空（读取不完整？），已中止")
    if not any(ace_sid == sid and kind.lower() == "allow" for ace_sid, kind in entries):
        raise SystemExit("凭据文件缺少当前用户的允许 ACE（读取不完整？），已中止")
    for ace_sid, kind in entries:
        if kind.lower() == "allow" and ace_sid != sid:
            raise SystemExit(f"凭据文件仍有其它主体的允许权限（{ace_sid}），已中止")


def _create_private_file_windows(path: str, sid: str) -> int:
    """用「仅当前 SID」的**受保护 DACL** 创建新文件（CREATE_NEW），返回写句柄。

    权限在 create 那一刻就定死：不存在「先按继承权限创建、再收紧」的窗口，别的进程也就
    没有机会抢在收紧前拿到读句柄（已打开的句柄不受后续 ACL 收紧影响）。
    """
    import ctypes
    import ctypes.wintypes as wt  # noqa: PLC0415

    advapi = ctypes.WinDLL("advapi32", use_last_error=True)
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)

    class SecurityAttributes(ctypes.Structure):
        _fields_ = [
            ("nLength", wt.DWORD),
            ("lpSecurityDescriptor", ctypes.c_void_p),
            ("bInheritHandle", wt.BOOL),
        ]

    sddl = f"D:P(A;;FA;;;{sid})"
    sd = ctypes.c_void_p()
    size = wt.DWORD()
    convert = advapi.ConvertStringSecurityDescriptorToSecurityDescriptorW
    convert.argtypes = [
        wt.LPCWSTR,
        wt.DWORD,
        ctypes.POINTER(ctypes.c_void_p),
        ctypes.POINTER(wt.DWORD),
    ]
    convert.restype = wt.BOOL
    if not convert(sddl, 1, ctypes.byref(sd), ctypes.byref(size)):
        raise SystemExit(f"构造受保护 DACL 失败（Windows 错误 {ctypes.get_last_error()}）")
    sa = SecurityAttributes(ctypes.sizeof(SecurityAttributes), sd, False)
    create_file = kernel.CreateFileW
    create_file.argtypes = [
        wt.LPCWSTR,
        wt.DWORD,
        wt.DWORD,
        ctypes.POINTER(SecurityAttributes),
        wt.DWORD,
        wt.DWORD,
        ctypes.c_void_p,
    ]
    create_file.restype = ctypes.c_void_p
    generic_write = 0x40000000
    create_new = 1
    file_attribute_normal = 0x80
    handle = create_file(
        path, generic_write, 0, ctypes.byref(sa), create_new, file_attribute_normal, None
    )
    kernel.LocalFree(sd)
    if handle in (None, 0, ctypes.c_void_p(-1).value):
        raise SystemExit(f"创建凭据临时文件失败（Windows 错误 {ctypes.get_last_error()}）")
    return int(handle)


def _write_windows_handle(handle: int, data: bytes) -> None:
    import ctypes
    import ctypes.wintypes as wt  # noqa: PLC0415

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    written = wt.DWORD()
    buf = ctypes.create_string_buffer(data, len(data))
    write_file = kernel.WriteFile
    write_file.argtypes = [
        ctypes.c_void_p,
        ctypes.c_void_p,
        wt.DWORD,
        ctypes.POINTER(wt.DWORD),
        ctypes.c_void_p,
    ]
    write_file.restype = wt.BOOL
    if not write_file(ctypes.c_void_p(handle), buf, len(data), ctypes.byref(written), None):
        raise SystemExit(f"写入凭据临时文件失败（Windows 错误 {ctypes.get_last_error()}）")
    if written.value != len(data):
        raise SystemExit("凭据临时文件写入不完整，已中止")


def _close_windows_handle(handle: int) -> None:
    import ctypes  # noqa: PLC0415

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.CloseHandle(ctypes.c_void_p(handle))


def _atomic_write_secret(path: str, data: bytes) -> None:
    """同目录临时文件：**创建那一刻**就把权限定成仅当前用户，再通过同一句柄写入明文，
    最后原子替换目标。

    直接写目标文件会有一段时间按 umask 权限落着明文；「先创建再收紧 ACL」也会留下别人
    抢先拿读句柄的窗口（已打开的句柄不受后续收紧影响）。所以 Windows 用受保护 DACL 的
    `CreateFileW` 创建、POSIX 用 `O_CREAT|O_EXCL, 0o600` 创建，全程不按路径重新打开。
    """
    directory = os.path.dirname(os.path.abspath(path))
    os.makedirs(directory, exist_ok=True)
    if sys.platform == "win32":
        sid = _current_windows_sid()
        tmp = os.path.join(directory, f".zcode-tokens-{secrets.token_hex(8)}")
        handle = _create_private_file_windows(tmp, sid)
        try:
            # 先校验（此时还是空文件，没有明文），再写入。
            _verify_windows_acl(tmp, sid)
            _write_windows_handle(handle, data)
        except BaseException:
            _close_windows_handle(handle)
            try:
                os.unlink(tmp)
            except OSError:
                pass
            raise
        _close_windows_handle(handle)
        try:
            os.replace(tmp, path)
        except BaseException:
            # 替换失败（目标被占用等）不能把已写入的明文临时文件留在同目录。
            try:
                os.unlink(tmp)
            except OSError:
                pass
            raise
        return

    fd, tmp = tempfile.mkstemp(prefix=".zcode-tokens-", dir=directory)
    try:
        os.fchmod(fd, 0o600)
        if os.fstat(fd).st_mode & 0o077:
            raise SystemExit("临时文件权限无法收紧到 0600，已中止")
        written = 0
        while written < len(data):
            written += os.write(fd, data[written:])
        os.fsync(fd)
        os.close(fd)
        fd = -1
        os.replace(tmp, path)
        tmp = ""
    finally:
        if fd >= 0:
            os.close(fd)
        if tmp:
            try:
                os.unlink(tmp)
            except OSError:
                pass


def write_toml(path: str, jwt: str, bm: str) -> int:
    """只改**官方金融 MCP** 的 headers 两组 Bearer 值；写回前用解析结果做语义校验。

    - 官方 server 由**解析后的 TOML**判定（url 前缀），不靠文本扫描猜；
    - 文本替换只负责保留注释/排版；替换后重新解析，确认「除官方 server 的两个 header
      外语义零变化」，且每个官方 server 都真的更新到了新值；
    - 写入走同目录临时文件（0600 / Windows 仅当前用户 ACL）+ 原子替换；校验失败时
      原文件不动。任何「应更新而未更新」都会显式报错，不会静默写 0 处。
    """
    # 软链接配置：读的时候会跟随链接，写必须落到**链接指向的真实文件**——否则
    # os.replace 会把链接本身替换成普通文件，原目标仍留着旧凭据。
    path = os.path.realpath(path)
    with open(path, "rb") as f:
        before_bytes = f.read()
    before_doc = _load_toml_bytes(before_bytes)
    official = _official_servers(before_doc)
    if not official:
        raise SystemExit(
            f"配置里没有官方金融 MCP（url 需以 {OFFICIAL_URL_PREFIX} 开头），未写入任何内容"
        )

    # newline=""：关闭通用换行翻译，CRLF 文件读进来仍带 \r\n（默认模式会把 \r\n 折成 \n，
    # 写回时整个文件被静默改成 LF）。BOM 单独记下来：解析前剥掉（tomllib 不认 BOM），
    # 写回时按原文件是否带 BOM 原样保留。
    bom = before_bytes.startswith(b"\xef\xbb\xbf")
    with open(path, encoding="utf-8-sig" if bom else "utf-8", newline="") as f:
        lines = f.read().splitlines(keepends=True)
    updated, replaced = _splice_auth_lines(lines, official, jwt, bm)

    after_doc = _load_toml_bytes(updated.encode("utf-8"))
    after_servers = ((after_doc.get("mcp") or {}).get("servers") or {})
    missing = []
    for name in sorted(official):
        headers = (after_servers.get(name) or {}).get("headers") or {}
        if (
            headers.get("Authorization") != f"Bearer {jwt}"
            or headers.get("X-Bigmodel-Authorization") != f"Bearer {bm}"
        ):
            missing.append(name)
    if missing:
        raise SystemExit(
            "以下官方 MCP 的 headers 未能按预期更新（表写法未被识别？）："
            + "、".join(missing)
            + "；原文件未改动"
        )
    if _strip_official_headers(after_doc, official) != _strip_official_headers(
        before_doc, official
    ):
        raise SystemExit("写回会改动官方 MCP 之外的内容，已中止（原文件未改动）")

    _atomic_write_secret(
        path, (b"\xef\xbb\xbf" if bom else b"") + updated.encode("utf-8")
    )
    return replaced


def write_snapshot(path: str, jwt: str, bm: str) -> None:
    """导出一份可直接粘贴进 rclaw.toml 的 [mcp.servers.*] TOML 片段。

    写出的是明文令牌:目标文件必须放在不入库的位置(仓库内示例见
    docs/zhipu-mcp-credentials.toml,已加入 .gitignore)。
    """
    stamp = _dt.datetime.now().isoformat(timespec="seconds")
    lines = [
        "# ZCode 金融 MCP 凭据快照（由 scripts/zcode_tokens.py --snapshot 生成）",
        f"# 生成时间：{stamp}",
        "#",
        "# 用法：把下面每个 [mcp.servers.*] 段整段复制到 rclaw.toml 的 [mcp] 之后；",
        "#      令牌随 ZCode 登录态轮换，过期/401 时重跑脚本再覆盖本文件即可。",
        "#",
        "# ⚠ 本文件含登录凭据明文：不要提交到 git（仓库已 .gitignore）、不要外传。",
        "",
    ]
    for name, url in OFFICIAL_MCP_SERVERS:
        lines.extend([
            f"[mcp.servers.{name}]",
            f'url = "{url}"',
            f"[mcp.servers.{name}.headers]",
            f'Authorization = "Bearer {jwt}"',
            f'X-Bigmodel-Authorization = "Bearer {bm}"',
            "",
        ])
    body = "\n".join(lines)
    # 自检：生成内容必须能被 TOML 解析，且 server 列表与常量表一致、header 是新令牌。
    doc = _load_toml_bytes(body.encode("utf-8"))
    servers = ((doc.get("mcp") or {}).get("servers") or {})
    expected = {name for name, _ in OFFICIAL_MCP_SERVERS}
    if set(servers) != expected:
        raise SystemExit("快照内容自检失败（server 列表不一致），已中止")
    for name in expected:
        headers = servers[name].get("headers") or {}
        if (
            headers.get("Authorization") != f"Bearer {jwt}"
            or headers.get("X-Bigmodel-Authorization") != f"Bearer {bm}"
        ):
            raise SystemExit(f"快照内容自检失败（{name} 的 headers 不正确），已中止")
    # 临时文件（0600 / Windows 仅当前用户 ACL）写好再原子替换：不会有一段时间按 umask
    # 落着明文（覆盖时还会沿用旧权限），Windows 上 chmod 也管不到读取 ACL。
    _atomic_write_secret(path, body.encode("utf-8"))


def main() -> None:
    ap = argparse.ArgumentParser(description="提取 ZCode 金融 MCP 双令牌(解密本机凭据)")
    ap.add_argument("--print", action="store_true", help="明文输出两个令牌(默认脱敏)")
    ap.add_argument("--probe", action="store_true", help="提取后实测网关 initialize + 真实工具调用")
    ap.add_argument("--write", metavar="PATH", help="就地更新指定 rclaw.toml 的两组 headers")
    ap.add_argument(
        "--snapshot",
        metavar="PATH",
        help="导出可直接粘贴的 [mcp.servers.*] TOML 片段(明文,路径须不入库)",
    )
    args = ap.parse_args()

    jwt, bm = load_tokens()
    stamp = _dt.datetime.now().isoformat(timespec="seconds")

    if args.write or args.snapshot:
        # 写出前先校验:绝不让「解密失败/格式变化」把密文写进用户配置。
        for label, token in (("zcodejwttoken", jwt), ("bigmodel token", bm)):
            if not _looks_like_jwt(token):
                raise SystemExit(f"{label} 解密结果不是 JWT(长度 {len(token)}),已拒绝写出")

    if args.write:
        n = write_toml(args.write, jwt, bm)
        print(f"[{stamp}] 已更新 {args.write} 的 {n} 处 header 值(重启 rclaw 后生效)")
    if args.snapshot:
        write_snapshot(args.snapshot, jwt, bm)
        print(f"[{stamp}] 已导出 {args.snapshot}（含明文令牌,勿提交）")
    if args.print:
        print(f"Authorization={jwt}")
        print(f"X-Bigmodel-Authorization={bm}")
    else:
        print(f"[{stamp}] zcodejwttoken: {jwt[:6]}…(len={len(jwt)})")
        print(f"[{stamp}] bigmodel token: {bm[:6]}…(len={len(bm)})")
        iat = _issued_at(jwt)
        if iat:
            days = (_dt.datetime.now(_dt.timezone.utc) - iat).total_seconds() / 86400
            print(f"[{stamp}] 令牌签发于 {iat.isoformat()}(约 {days:.1f} 天前);两份令牌均无 exp 声明,"
                  f"有效性以服务器端会话为准——用 --probe 实测,不要按天数猜")
    if args.probe:
        print("probe:", probe(jwt, bm))


def _issued_at(token: str):
    """解码 JWT 载荷的 iat(不验签、不输出令牌本体);无 iat 返回 None。"""
    try:
        payload = token.split(".")[1]
        payload += "=" * (-len(payload) % 4)
        claims = json.loads(base64.urlsafe_b64decode(payload))
        return _dt.datetime.fromtimestamp(claims["iat"], _dt.timezone.utc) if "iat" in claims else None
    except Exception:  # noqa: BLE001 — 非 JWT 形态或无 iat 时不阻塞主流程
        return None


if __name__ == "__main__":
    main()
