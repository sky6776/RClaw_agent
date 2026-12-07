//! 适配器共享的加密/编码/头工具。
//!
//! 只实现协议确实需要的原语（MD5、HMAC-SHA256、JWT exp、JS 兼容百分号编码），
//! 避免为几个算法引入额外依赖。

use base64::Engine as _;
use serde_json::Value;

use crate::error::{LlmError, Result};

/// 供身份校验诊断展示的有界顶层键名摘要，不读取响应值。
pub(super) fn response_key_summary(value: &Value) -> String {
    let Some(object) = value.as_object() else {
        return "keys(0)=[]".to_owned();
    };
    const MAX_BYTES: usize = 120;
    let mut summary = format!("keys({})=[", object.len());
    for (index, key) in object.keys().enumerate() {
        let name = if !key.is_empty()
            && key.len() <= 40
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            key.as_str()
        } else {
            "<omitted>"
        };
        if summary.len() + name.len() + 5 > MAX_BYTES {
            summary.push_str(",...");
            break;
        }
        if index != 0 {
            summary.push(',');
        }
        summary.push_str(name);
    }
    summary.push(']');
    summary
}

// ---------------------------------------------------------------------------
// MD5（GLM X-Sign、MiniMax x-signature/yy、元宝 X-Bus-Params-Md5）
// ---------------------------------------------------------------------------

const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

pub fn md5_hex(data: &[u8]) -> String {
    let mut state: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_le_bytes());

    for block in padded.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (index, chunk) in block.chunks_exact(4).enumerate() {
            m[index] = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        let (mut a, mut b, mut c, mut d) = (state[0], state[1], state[2], state[3]);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(MD5_K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(MD5_S[i]));
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
    }

    let mut out = String::with_capacity(32);
    for word in state {
        for byte in word.to_le_bytes() {
            out.push_str(&format!("{byte:02x}"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// HMAC-SHA256（Z.ai X-Signature / MiniMax 不需要，但 Z.ai 需要）
// ---------------------------------------------------------------------------

pub fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    const BLOCK: usize = 64;
    let mut key_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        key_block[..digest.len()].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    let mut outer = Sha256::new();
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    inner.update(ipad);
    inner.update(message);
    outer.update(opad);
    outer.update(inner.finalize());
    let digest = outer.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

// ---------------------------------------------------------------------------
// 随机/编码
// ---------------------------------------------------------------------------

pub fn random_hex(bytes: usize) -> String {
    use rand::RngCore;
    let mut buffer = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buffer);
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// UUID v4 字符串。
pub fn uuid_v4() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{}-{}-{}-{}-{}",
        hex(&bytes[0..4]),
        hex(&bytes[4..6]),
        hex(&bytes[6..8]),
        hex(&bytes[8..10]),
        hex(&bytes[10..16])
    )
}

/// 32 位十六进制（无连字符），MiMo 的 msgId/conversationId 形态。
pub fn uuid_simple() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex(&bytes)
}

/// 15 位 base62 随机串：元宝会话 id 的官网形状（如 `0Sbe0JtrSoC`，
/// `A-Za-z0-9` 混合大小写+数字，无连字符，URL 安全、可直接进路径/请求头）。
/// 用 `gen_range` 均匀采样（字节对 62 取模会有 8 个字符各 5/256 的偏差）。
pub fn nanoid_base62(len: usize) -> String {
    const ALPHABET: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| ALPHABET[rng.gen_range(0..62)] as char)
        .collect()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// JS `encodeURIComponent`：保留 `A-Z a-z 0-9 - _ . ! ~ * ' ( )`，其余按 UTF-8 字节 `%XX`。
pub fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric()
            || matches!(ch, '-' | '_' | '.' | '!' | '~' | '*' | '\'' | '(' | ')')
        {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `URLSearchParams` 值编码：同 encodeURIComponent，但空格写成 `+`。
pub fn form_encode(value: &str) -> String {
    encode_uri_component(value).replace("%20", "+")
}

/// 只去掉**一对**包裹引号（MiMo `xiaomichatbot_ph` 的存储值形如 `"abc…=="`，
/// 2026-12-05 官网实测：URL 参数必须用去引号裸值，带引号 401）。单侧引号与
/// 多重引号不是已知形状，原样保留（服务端 401 会暴露，不静默吞）。
pub fn strip_wrap_quotes(value: &str) -> &str {
    match value.strip_prefix('"') {
        Some(inner) => inner.strip_suffix('"').unwrap_or(value),
        None => value,
    }
}

/// 查询串按插入顺序拼接（MiniMax 的 `yy` 依赖顺序，禁止排序）。
pub fn query_string(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", form_encode(key), form_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

// ---------------------------------------------------------------------------
// JWT
// ---------------------------------------------------------------------------

/// 读取 JWT 的 payload（不验签）；失败返回 None。
pub fn jwt_payload(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(payload))
        .ok()?;
    serde_json::from_slice(&decoded).ok()
}

pub fn jwt_exp(token: &str) -> Option<i64> {
    jwt_payload(token)?.get("exp")?.as_i64()
}

/// 从 JWT 读取字符串声明。
pub fn jwt_claim(token: &str, key: &str) -> Option<String> {
    jwt_payload(token)?.get(key)?.as_str().map(str::to_string)
}

// ---------------------------------------------------------------------------
// 头/JSON
// ---------------------------------------------------------------------------

pub fn header_map(pairs: &[(&str, &str)]) -> reqwest::header::HeaderMap {
    let mut map = reqwest::header::HeaderMap::new();
    for (name, value) in pairs {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            reqwest::header::HeaderValue::from_str(value),
        ) {
            map.insert(name, value);
        }
    }
    map
}

/// 读取 JSON 响应体（带上限），只保留结构化错误码。
pub async fn read_json(response: reqwest::Response, vendor: &str, cap: usize) -> Result<Value> {
    use crate::web::sse::{ensure_success, read_capped_body};
    let response = ensure_success(response, vendor).await?;
    let body = read_capped_body(response, cap).await;
    serde_json::from_str(&body)
        .map_err(|_| LlmError::BadResponse(format!("{vendor} 返回非 JSON 响应")))
}

/// 取嵌套字段的字符串。
pub fn str_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_str()
}

pub fn i64_at(value: &Value, path: &[&str]) -> Option<i64> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current
        .as_i64()
        .or_else(|| current.as_str().and_then(|text| text.parse().ok()))
}

/// 业务错误码 → 分类（统一各厂商的 auth/rate/quota 判定）。
/// 一次性上传授权（§19.2）：prepare 响应登记，PUT 前按 grant_id 原子领取。
///
/// 除完整 URL/method 外，还登记由 prepare 响应**推导**出的目标规则
/// （origin / bucket 路径 / 对象 key / 签名方案），消费时逐项对照。
#[derive(Debug, Clone)]
pub struct UploadGrant {
    pub method: String,
    pub url: String,
    pub vendor: String,
    pub send_id: String,
    pub upload_id: String,
    /// `https://host[:port]`
    pub origin: String,
    /// 对象路径的父目录（不含对象名），如 `/bucket/dir`
    pub bucket_path: String,
    /// 完整对象 key（按段校验）
    pub object_name: String,
    /// 该 URL 实际使用的预签名方案
    pub signature_scheme: SignatureScheme,
    /// 签发时的稳定账号指纹：上传必须发生在同一账号下（R14-02/A10）。
    pub account_fingerprint: String,
}

/// 预签名云厂商方案（与 host 家族必须一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureScheme {
    Aliyun,
    Tencent,
    Aws,
}

impl SignatureScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            SignatureScheme::Aliyun => "aliyun",
            SignatureScheme::Tencent => "tencent",
            SignatureScheme::Aws => "aws",
        }
    }
}

fn upload_grants() -> &'static std::sync::Mutex<std::collections::HashMap<String, UploadGrant>> {
    static GRANTS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, UploadGrant>>,
    > = std::sync::OnceLock::new();
    GRANTS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 登记一次上传授权（grant_id 一次性；精确 method/URL/附件身份在消费时核对）。
pub fn register_upload_grant(grant_id: &str, grant: UploadGrant) {
    if let Ok(mut guard) = upload_grants().lock() {
        guard.insert(grant_id.to_string(), grant);
    }
}

/// 原子领取并核对全部字段；不一致/不存在即拒绝（一次性）。
pub fn consume_upload_grant(
    grant_id: &str,
    method: &str,
    url: &str,
    vendor: &str,
    send_id: &str,
    upload_id: &str,
    account_fingerprint: &str,
) -> bool {
    let Ok(mut guard) = upload_grants().lock() else {
        return false;
    };
    let Some(expected) = guard.remove(grant_id) else {
        return false;
    };
    if expected.method != method
        || expected.url != url
        || expected.vendor != vendor
        || expected.send_id != send_id
        || expected.upload_id != upload_id
        || expected.account_fingerprint != account_fingerprint
    {
        return false;
    }
    // 目标规则必须仍与 URL 逐项一致（origin/bucket/对象 key/签名方案）。
    // 这里只做「语法重推导 + 逐项相等」，准入规则已在签发时由已验收清单把关。
    match derive_upload_target_unchecked(url) {
        Some((target, _)) => {
            target.origin == expected.origin
                && target.bucket_path == expected.bucket_path
                && target.object_name == expected.object_name
                && target.signature_scheme == expected.signature_scheme
        }
        None => false,
    }
}

/// 已验收的上传目标规则：origin + bucket 路径前缀 + 具体签名方案。
///
/// **必须来自真实账号的准备响应验收**（脱敏 fixture），不能由运行时响应自证。
/// 规则列表为空 = 该厂商的附件上传关闭（A10）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadTargetRule {
    pub origin: &'static str,
    pub bucket_prefix: &'static str,
    pub scheme: SignatureScheme,
}

/// 由 prepare 响应推导出的精确上传目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedUploadTarget {
    pub origin: String,
    pub bucket_path: String,
    pub object_name: String,
    pub signature_scheme: SignatureScheme,
}

/// 逐个解码路径段（拒绝编码后的分隔符与二次编码）。
fn decode_segment(segment: &str) -> Option<String> {
    let decoded = percent_decode(segment)?;
    if decoded.contains('/') || decoded.contains('\\') {
        return None;
    }
    Some(decoded)
}

/// 严格推导上传目标：HTTPS/443、无 userinfo/fragment、host 在 allowlist、
/// 签名方案与 host 家族一致、对象 key 按段精确匹配路径尾部。
/// 按**已验收规则**核验上传目标：origin 必须完全相等、路径必须以规则前缀开头、
/// 签名方案必须与规则一致；规则为空时一律拒绝（A10）。
pub fn derive_upload_target(
    url: &str,
    rules: &[UploadTargetRule],
) -> Option<(DerivedUploadTarget, reqwest::Url)> {
    if rules.is_empty() {
        return None;
    }
    let (target, parsed) = derive_upload_target_unchecked(url)?;
    let matched = rules.iter().any(|rule| {
        rule.origin == target.origin
            && rule.scheme == target.signature_scheme
            && parsed.path().starts_with(rule.bucket_prefix)
    });
    matched.then_some((target, parsed))
}

/// 只在有规则时使用：纯语法推导（origin/bucket/对象 key/签名方案）。
fn derive_upload_target_unchecked(url: &str) -> Option<(DerivedUploadTarget, reqwest::Url)> {
    let parsed = reqwest::Url::parse(url.trim()).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    if let Some(port) = parsed.port() {
        if port != 443 {
            return None;
        }
    }
    if parsed.fragment().is_some() {
        return None;
    }
    let host = parsed
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let raw_path = parsed.path().to_ascii_lowercase();
    // 编码后的分隔符与二次编码都是歧义目标，直接拒绝。
    if raw_path.contains("%2f") || raw_path.contains("%5c") || raw_path.contains("%25") {
        return None;
    }
    // 预签名结构必须匹配已知云厂商之一（键名大小写不敏感）。
    let query = parsed.query().unwrap_or("");
    let mut params: std::collections::BTreeMap<String, String> = Default::default();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = key.to_ascii_lowercase();
        // 重复签名字段 = 歧义目标，直接拒绝。
        if params.insert(key, value.to_string()).is_some() {
            return None;
        }
    }
    let value_of = |name: &str| params.get(name).map(String::as_str).unwrap_or("");
    let non_empty = |name: &str| !value_of(name).trim().is_empty();
    let aliyun = non_empty("ossaccesskeyid")
        && non_empty("signature")
        && non_empty("expires")
        && value_of("expires").chars().all(|ch| ch.is_ascii_digit());
    let tencent = non_empty("q-sign-algorithm")
        && non_empty("q-ak")
        && non_empty("q-signature")
        && non_empty("q-key-time");
    let aws = non_empty("x-amz-algorithm")
        && non_empty("x-amz-credential")
        && non_empty("x-amz-signature")
        && non_empty("x-amz-date");
    // host 家族与签名方案必须一致（同一云的不同租户/父路径都不能借道）。
    let family = if host.ends_with("aliyuncs.com") {
        Some(SignatureScheme::Aliyun)
    } else if host.ends_with("myqcloud.com") {
        Some(SignatureScheme::Tencent)
    } else if host.ends_with("amazonaws.com") {
        Some(SignatureScheme::Aws)
    } else {
        None
    };
    let signature_scheme = match family {
        Some(SignatureScheme::Aliyun) if aliyun => SignatureScheme::Aliyun,
        Some(SignatureScheme::Tencent) if tencent => SignatureScheme::Tencent,
        Some(SignatureScheme::Aws) if aws => SignatureScheme::Aws,
        Some(_) => return None,
        None => {
            // 厂商自有域：必须**恰好匹配一种**已知方案，并把这一具体方案固定进
            // 规则（不再有「任一方案都行」的代理类型，B7）。
            match (aliyun, tencent, aws) {
                (true, false, false) => SignatureScheme::Aliyun,
                (false, true, false) => SignatureScheme::Tencent,
                (false, false, true) => SignatureScheme::Aws,
                _ => return None,
            }
        }
    };
    // 路径分段解码：任一段解码后含分隔符即歧义。
    let segments: Vec<String> = parsed
        .path()
        .split('/')
        .map(decode_segment)
        .collect::<Option<Vec<_>>>()?;
    let normalized_path = segments.join("/");
    let bucket_path = match normalized_path.rfind('/') {
        Some(index) => normalized_path[..index].to_string(),
        None => String::new(),
    };
    let object_name = segments.last().cloned().unwrap_or_default();
    if object_name.is_empty() || object_name == "." || object_name == ".." {
        return None;
    }
    let origin = format!(
        "https://{}{}",
        host,
        parsed
            .port()
            .map(|port| format!(":{port}"))
            .unwrap_or_default()
    );
    Some((
        DerivedUploadTarget {
            origin,
            bucket_path,
            object_name,
            signature_scheme,
        },
        parsed,
    ))
}

/// 校验对象名与路径尾部按段完全一致（不同父路径的同名 key 必须拒绝）。
pub fn object_path_matches(parsed: &reqwest::Url, object_name: &str) -> bool {
    let want: Vec<String> = object_name
        .trim()
        .trim_start_matches('/')
        .split('/')
        .map(percent_decode)
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default();
    if want.is_empty() || want.iter().any(|segment| segment.is_empty()) {
        return false;
    }
    let got: Option<Vec<String>> = parsed.path().split('/').map(decode_segment).collect();
    let Some(got) = got else {
        return false;
    };
    got.len() >= want.len() && got[got.len() - want.len()..] == want[..]
}

/// 最小百分号解码（只用于对象名核对）。
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            // 非法/截断的百分号转义是歧义编码：直接判失败，不做宽松解码。
            let hex = input.get(index + 1..index + 3)?;
            let value = u8::from_str_radix(hex, 16).ok()?;
            out.push(value);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(out).ok()
}

/// 通用截断判定：厂商 finish/stop 原因里出现 length 语义（§15.6/§16.6）。
///
/// 各厂商字段名不同（finish_reason / finishReason / stop_reason / choices[].…），
/// 这里做保守的字符串匹配；只认明确的长度停止值。
pub fn length_stop(value: &serde_json::Value) -> bool {
    const KEYS: &[&str] = &[
        "finish_reason",
        "finishReason",
        "stop_reason",
        "stopReason",
        "finish_reason_type",
        "finishReasonType",
        "stop",
    ];
    for key in KEYS {
        if let Some(reason) = value.get(*key).and_then(|item| item.as_str()) {
            let lower = reason.trim().to_ascii_lowercase();
            if lower.contains("length")
                || lower.contains("max_token")
                || lower == "max_output"
                || lower == "max_output_tokens"
            {
                return true;
            }
        }
    }
    if let Some(choices) = value.get("choices").and_then(|item| item.as_array()) {
        for choice in choices {
            if length_stop(choice) {
                return true;
            }
        }
    }
    if let Some(data) = value.get("data") {
        if data.is_object() && length_stop(data) {
            return true;
        }
    }
    false
}

pub fn classify_code(code: &str) -> Option<crate::web::WebErrorKind> {
    let lower = code.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("captcha") {
        return Some(crate::web::WebErrorKind::Captcha);
    }
    if lower.contains("unauthenticated")
        || lower.contains("unauthorized")
        || lower.contains("invalid_token")
        || lower.contains("token_invalid")
        || lower.contains("session_expired")
        || lower.contains("sessionexpired")
        || lower.contains("auth")
        || lower.contains("login")
    {
        return Some(crate::web::WebErrorKind::AuthExpired);
    }
    if lower.contains("rate") || lower.contains("429") || lower.contains("busy") {
        return Some(crate::web::WebErrorKind::RateLimited);
    }
    // 元宝限流伪装文案（2026-12-05 实锤：超频后官网自己也吃同文案，
    // 「服务繁忙，请稍后再试」= RateLimited 而非协议失败；真机曾在
    // protocol_aborted 名下）。匹配原始码文本（非 lower——中文不受影响）。
    if code.contains("繁忙") || code.contains("稍后再试") {
        return Some(crate::web::WebErrorKind::RateLimited);
    }
    if lower.contains("quota") || lower.contains("insufficient") || lower.contains("balance") {
        return Some(crate::web::WebErrorKind::QuotaExhausted);
    }
    if lower.contains("permission")
        || lower.contains("forbidden")
        || lower.contains("not available")
        || lower.contains("403")
    {
        return Some(crate::web::WebErrorKind::Forbidden);
    }
    None
}

/// 已实证的厂商完整码值（显示白名单）：只有这些值可以拼进用户可见错误。
/// r4-P0：任意未知短数字（含短信验证码形状）与其余任意输入只参与本地分类，
/// 不透出——显示与归类两个出口共用此门槛。新码值须先有协议/抓包证据再加表
///（当前证据：glm.md 探针/真机 10061、40003、40004、40012、40102、40103；
/// zai FRONTEND_CAPTCHA_REQUIRED）。
pub const KNOWN_VENDOR_CODES: &[&str] = &[
    "10061",
    "40003",
    "40004",
    "40012",
    "40102",
    "40103",
    "FRONTEND_CAPTCHA_REQUIRED",
];

/// 厂商码显示过滤（SSE 业务帧与非 2xx 错误链路同治）：整串**精确匹配**已
/// 实证码表才放行；其余一律空串（= 不附码，保留固定分类文案）。字符串不做
/// trim、不做字符级删改——边缘空白/夹带字符即拒。
pub fn sanitize_vendor_code(value: &serde_json::Value) -> String {
    let text = match value {
        serde_json::Value::Number(number) => number.to_string(),
        serde_json::Value::String(text) => text.clone(),
        _ => return String::new(),
    };
    if KNOWN_VENDOR_CODES.contains(&text.as_str()) {
        text
    } else {
        String::new()
    }
}

/// 每个上游请求的实际发送入口：构造完成后、发送前与等待期间都优先处理取消。
///
/// 外层 `select!` 只在适配器 future 让出时才有机会观察撤销；请求在构造与
/// 发送之间、以及一次 `send` 内部都可能错过，所以发送点本身必须复核
/// 租约令牌（§18.1/§19.1）。
pub(crate) trait SendWithCancel {
    async fn send_with_cancel(
        self,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<reqwest::Response>;
}

impl SendWithCancel for reqwest::RequestBuilder {
    async fn send_with_cancel(
        self,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<reqwest::Response> {
        if let Some(token) = cancel {
            if token.is_cancelled() {
                return Err(super::super::cancelled_transport_error());
            }
        }
        let future = self.send();
        match cancel {
            Some(token) => tokio::select! {
                biased;
                _ = token.cancelled() => Err(super::super::cancelled_transport_error()),
                result = future => result.map_err(|error| crate::error::transport_error(&error)),
            },
            None => future
                .await
                .map_err(|error| crate::error::transport_error(&error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_yuanbao_busy_disguise_as_rate_limited() {
        // 2026-12-05 实锤：元宝超频（官网自己也吃同文案）→ 流内
        // event: error + 「服务繁忙，请稍后再试。」= RateLimited，
        // 不是 protocol_aborted（真机曾在该名下误报）。
        for msg in ["服务繁忙，请稍后再试。", "系统繁忙，请稍后再试"] {
            assert_eq!(
                classify_code(msg),
                Some(crate::web::WebErrorKind::RateLimited),
                "{msg} 应归类限流"
            );
        }
        assert_eq!(
            classify_code("busy, try again"),
            Some(crate::web::WebErrorKind::RateLimited)
        );
        // 其它既有分类不受影响。
        assert_eq!(
            classify_code("unauthorized"),
            Some(crate::web::WebErrorKind::AuthExpired)
        );
        assert_eq!(classify_code(""), None);
    }

    #[test]
    fn sanitize_vendor_code_whitelists_proven_shapes() {
        use serde_json::json;
        // 已实证形状：短数字码 + 短 ASCII 标识符。
        assert_eq!(sanitize_vendor_code(&json!(10061)), "10061");
        assert_eq!(sanitize_vendor_code(&json!("10061")), "10061");
        assert_eq!(sanitize_vendor_code(&json!(40003)), "40003");
        assert_eq!(
            sanitize_vendor_code(&json!("FRONTEND_CAPTCHA_REQUIRED")),
            "FRONTEND_CAPTCHA_REQUIRED"
        );
        // r4-P0：未知码值一律丢弃（含验证码形状的未知短数字）——只认码表。
        // 敏感/任意形状：手机号形状、超长、多行、夹带其它字符、短不透明
        // 令牌、带连字符号码、带边缘空白的数字、未知短数字、非字符串/数字
        // 类型、空串、小数/负数、>10 位数字。
        for rejected in [
            json!("13800138000"),
            json!("A".repeat(64)),
            json!("line1\nline2"),
            json!("token ey.ab.cd"),
            json!("abc123"),
            json!("138-0013-8000"),
            json!(" 10061\n"),
            json!("4321"), // 未知短数字（验证码形状）不在码表
            json!(true),
            json!({"k": 1}),
            json!(""),
            json!(1.5),
            json!(-10061),
            json!(123456789012_i64),
        ] {
            assert!(
                sanitize_vendor_code(&rejected).is_empty(),
                "must drop: {rejected}"
            );
        }
    }

    #[test]
    fn nanoid_base62_shape() {
        // 元宝会话 id 用途：长度精确、字符集 base62（URL 安全，直接进路径）。
        let id = nanoid_base62(15);
        assert_eq!(id.len(), 15);
        assert!(id.chars().all(|ch| ch.is_ascii_alphanumeric()));
        assert!(nanoid_base62(0).is_empty());
    }

    #[test]
    fn md5_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"The quick brown fox jumps over the lazy dog"),
            "9e107d9d372bb6826bd81d3542a419d6"
        );
        // GLM 已知向量
        assert_eq!(
            md5_hex(
                b"1790732179905-75988225830f4d93b6702dcd0a2e9baf-8a1317a7468aa3ad86e997d08f3f31cb"
            ),
            "a32ee7a2876ad44e6658475f0a7c69eb"
        );
    }

    #[test]
    fn hmac_sha256_vector() {
        // RFC 4231 Test Case 1
        assert_eq!(
            hmac_sha256_hex(&[0x0b; 20], b"Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn encodeuri_component_matches_js() {
        assert_eq!(encode_uri_component("a b"), "a%20b");
        assert_eq!(encode_uri_component("-_.!~*'()"), "-_.!~*'()");
        assert_eq!(encode_uri_component("/api/x?a=1"), "%2Fapi%2Fx%3Fa%3D1");
        assert_eq!(form_encode("a b"), "a+b");
    }

    #[test]
    fn jwt_exp_is_read() {
        // {"exp":1700000000}
        let token = "eyJhbGciOiJub25lIn0.eyJleHAiOjE3MDAwMDAwMDB9.";
        assert_eq!(jwt_exp(token), Some(1_700_000_000));
        assert_eq!(jwt_exp("not-a-jwt"), None);
    }
}
