//! 智谱清言（chatglm.cn）适配器。
//!
//! 协议依据：`work_tmp/webproto/glm.md`（2026-11-30）+ 2026-12-06 官方
//! Android app 3.6.4 反编译（work_tmp/glmapp_ws）+ 手机/PC 双网探针矩阵
//! + 内置浏览器 H5 抓包（work_tmp/rust_probe / glm_phone_capture3.ndjson）。
//! - 头集取自 app `HeaderInterceptor`：UA=`okhttp/4.9.1 DeviceId/<32hex>`、
//!   `X-App-Platform: android`、`X-Timestamp` 为校验位变形格式（见
//!   `mangle_timestamp`），签名串与变形时间戳一致；
//! - **WAF 按客户端类别分桶**（§33.6 定案）：app 类（本形状）要求变形时间戳、
//!   TLS 无要求（rustls 可达）；H5 类（WebView UA+h5 平台）用纯毫秒但硬绑
//!   Chromium TLS——rustls 不可达；
//! - **发送按身份分流**（方案 B，r2-R-E 更正模块口径）：app 手机验证码
//!   账号走账号 token（llj 端点，探针 resp_lljdirect.json 实证 200 SSE）；
//!   无凭据/旧 web 凭据走游客 token（`user-api/guest/access`，免登录）。
//!   2026-12-05 官网改版后 web 登录签发的 token 对聊天/续期/目录全部
//!   40102（user/info 身份查询仍可用）。聊天材料进程级缓存（按凭据指纹），
//!   失效自动重铸；
//! - `refresh_token` 是根凭据，`access_token` 24h，刷新会轮换 refresh；
//! - 聊天的 `messages` 只放**当前消息**，历史以 JSON 载荷塞进 text；
//! - SSE：顶层 `status=init|finish|error`，`parts[].status=init` 是增量、
//!   `finish` 是该段的权威全文；没有 `[DONE]`。

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::util::SendWithCancel as _;
use crate::error::{LlmError, Result};
use crate::provider::{OnReasoning, OnText};

use super::super::projection::{WebMedia, WebPrompt};
use super::super::sse::{self, Control, ReadOutcome, SseLimits};
use super::super::{
    catalog::canonical_id, StreamEnd, WebCredential, WebErrorKind, WebModel, WebProvider, WebReply,
    WebVendor,
};
use super::util;

const BASE: &str = "https://chatglm.cn";
const SIGN_SECRET: &str = "8a1317a7468aa3ad86e997d08f3f31cb";
const ASSISTANT_ID: &str = "65940acff94777010aa6b796";
/// 2026-12-06 定案（官方 Android app 3.6.4 反编译 + 手机/PC 双网探针四变体
/// 矩阵）：WAF 两道规则——① X-Timestamp 必须是 app 的「校验位变形」格式
/// （纯毫秒 → 40012）；② UA/设备 id 必须是 app 客户端形状（Electron UA 或
/// 合成 id → 40004）。TLS 无关：rustls 按此形状在手机/PC 两网络均 200。
/// 头集取自 `HeaderInterceptor`/`x0.a`（ratel2 反编译，work_tmp/glmapp_ws），
/// 探针实证见 work_tmp/rust_probe（backend2/guest 变体 200）。
const UA: &str = "okhttp/4.9.1 DeviceId/{device}";
const APP_VERSION_CODE: &str = "3060400";
const EXP_GROUPS: &str = "0";

const CHAT_PATH: &str = "/chatglm/backend-api/assistant/stream";

/// 游客接入端点。探针 A/B 实证（2026-12-06，同头同体）：
/// `user-api/guest/access` → 200 `status=0`；多一段 `user/` 的
/// `user-api/user/guest/access` → 404 `not found`（r26 真机回归的根因：
/// 游客铸造全失败）。改路径必须先重跑探针 guest / guestuser 变体。
const GUEST_ACCESS_PATH: &str = "/chatglm/user-api/guest/access";

/// app 账号聊天端点（原始包定案，2026-12-06 晚）：官方 app 的文本主聊是
/// `llj-api/v1/stream`（`LLJCallViewModel.t()`：`Request…"llj-api/v1/stream"，
/// body=ChatRequestParam，Accept `text/event-stream; charset=utf-8`，SSE
/// `data: {json}`）。探针实证：app 手机号 token 对网页端点
/// `backend-api/assistant/stream` 一律 403「无权使用该模型」/40102，对
/// llj 端点 200 SSE（resp_lljdirect.json）；空 `conversation_id` 服务端
/// 自动建会话（帧内回带）。
const ACCOUNT_CHAT_PATH: &str = "/chatglm/llj-api/v1/stream";

pub async fn chat(
    provider: &WebProvider,
    prompt: &WebPrompt,
    on_text: OnText,
    on_reasoning: OnReasoning,
) -> Result<WebReply> {
    provider.check_active()?;
    let credential = provider.credential();
    // 发送材料分流（方案 B + §33.6）：app 手机验证码凭据直接用账号 token
    // （探针实证可聊天）；其余（无凭据/旧 web 凭据）走游客 token（免登录，
    // 探针实证可用）。
    let account_token = if is_phone_credential(credential) {
        Some(
            credential
                .require("access_token", "access token")?
                .to_string(),
        )
    } else {
        None
    };
    let bearer_token = match &account_token {
        Some(token) => token.clone(),
        None => {
            ensure_guest_chat(credential, provider.cancel_ref())
                .await?
                .token
        }
    };

    if !prompt.media.is_empty() {
        return Err(LlmError::Web {
            kind: WebErrorKind::Unavailable,
            message: "智谱清言的图片上传被 WAF 阻断（40012），当前模型不支持图片".to_string(),
        });
    }

    // 2026-12-05 官网 bundle 解码 + 抓包：chat_mode 承载思考档（快速→""、
    // 深度→"thinking"、极致→"deep_thinking"），reasoning_effort 恒 "high"。
    // app 账号路径（llj）的 ChatRequestParam 没有 selected_model/chat_mode/
    // is_networking 字段——思考档/联网选择暂不适用账号分支（原始包形状）。
    let effort = provider.effort().unwrap_or("");
    let chat_mode = match effort {
        "off" | "" => "",
        "max" => "deep_thinking",
        _ => "thinking",
    };

    // 请求体按身份分流（原始包定案）：
    // - 游客/旧 web：官网 backend-api 形状（2026-12-05 抓包）。
    // - app 手机账号：llj ChatRequestParam 形状（反编译 ChatRequestParam +
    //   LLJCallViewModel；meta_data 字段集见 bean，无 selected_model 家族）。
    let body = if account_token.is_some() {
        json!({
            "assistant_id": ASSISTANT_ID,
            "chat_type": "user_chat",
            "conversation_id": "",
            "is_cache": 0,
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": prompt.plain_text()}]
            }],
            "meta_data": {
                "channel": "",
                "chat_source": 0,
                "if_plus_model": false,
                "input_question_type": "xxxx",
                "is_test": false,
                "need_make_digital_human_room": 0,
                "pds": "",
                "pdt": "",
                "platform": "android",
                "question_type": "",
                "tm": "android"
            }
        })
    } else {
        // meta_data 对齐官网当前请求形状（2026-12-05 抓包）：无 draft_id/quote_log_id，
        // cogview.rm_label_watermark=false，reasoning_effort 恒 "high"。
        json!({
            "assistant_id": ASSISTANT_ID,
            "conversation_id": "",
            "project_id": "",
            "chat_type": "user_chat",
            "meta_data": {
                "cogview": {"rm_label_watermark": false},
                "is_test": false,
                "input_question_type": "xxxx",
                "channel": "",
                "chat_mode": chat_mode,
                "reasoning_effort": "high",
                "selected_model": provider.model().vendor_model,
                "is_networking": provider.search(),
                "platform": "pc"
            },
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": prompt.plain_text()}]
            }]
        })
    };
    let chat_path = if account_token.is_some() {
        ACCOUNT_CHAT_PATH
    } else {
        CHAT_PATH
    };

    provider.check_active()?;

    let response = provider
        .client()
        .post(format!("{BASE}{chat_path}"))
        .headers(headers(credential, &bearer_token, true)?)
        .json(&body)
        .send_with_cancel(provider.cancel_ref())
        .await?;
    // 游客 token 失效（401）：清缓存重铸一次再试；仍失败按原错误返回。
    // 账号 token（app 手机凭据）失效直接按 AuthExpired 返回——续期由
    // runtime 的账号链路接管，不偷偷降级游客（同票内身份必须一致）。
    let response = match sse::ensure_success(response, "智谱清言").await {
        Err(error)
            if account_token.is_none()
                && matches!(
                    &error,
                    LlmError::Web {
                        kind: WebErrorKind::AuthExpired,
                        ..
                    }
                ) =>
        {
            clear_guest_cache(credential);
            let retry = ensure_guest_chat(credential, provider.cancel_ref()).await?;
            let retried = provider
                .client()
                .post(format!("{BASE}{CHAT_PATH}"))
                .headers(headers(credential, &retry.token, true)?)
                .json(&body)
                .send_with_cancel(provider.cancel_ref())
                .await?;
            sse::ensure_success(retried, "智谱清言").await?
        }
        other => other?,
    };

    let mut state = StreamState::default();
    // llj（app 账号端点）的最后一帧**不以换行结尾**——探针 resp_lljdirect.json
    // 实证（3 帧，末帧裸 JSON 收尾）。EOF 尾帧容忍只开在账号分支；游客的
    // web 端点保持严格（无换行 EOF = 截断，按失败处理）。
    let outcome = sse::read_sse(
        response,
        SseLimits::default(),
        account_token.is_some(),
        |event| {
            if event.data.trim().is_empty() {
                return Ok(Control::Continue);
            }
            let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
                // §15.6/§16.6：JSON 解码失败按协议失败处理（空帧在上面已跳过）。
                state.business_error = true;
                state.error.get_or_insert(WebErrorKind::ProtocolAborted);
                return Ok(Control::Continue);
            };
            state.apply(&value, &on_text, &on_reasoning)?;
            Ok(Control::Continue)
        },
    )
    .await?;

    let end = if state.business_error {
        StreamEnd::BusinessError
    } else if state.finished {
        StreamEnd::Completed
    } else {
        match outcome {
            ReadOutcome::Completed => StreamEnd::Completed,
            ReadOutcome::Eof => StreamEnd::TransportClosed,
        }
    };
    Ok(WebReply {
        text: state.emitted,
        reasoning: state.reasoning,
        usage: None,
        end,
        vendor_stop: state.vendor_stop,
        error: state.error,
        vendor_code: (!state.raw_code.is_empty()).then_some(state.raw_code),
    })
}

#[derive(Debug, Default)]
struct StreamState {
    /// 已经推给 UI 的答案文本（用于成功判定与 finish 去重）。
    emitted: String,
    reasoning: Option<String>,
    /// logic_id → 已推送的该段增量。
    segments: std::collections::HashMap<String, (bool, String)>,
    finished: bool,
    business_error: bool,
    error: Option<WebErrorKind>,
    vendor_stop: Option<String>,
    /// 业务错误帧的原始码（白名单字符集；诊断透传进 WebReply.vendor_code）。
    raw_code: String,
}

impl StreamState {
    fn apply(&mut self, value: &Value, on_text: &OnText, on_reasoning: &OnReasoning) -> Result<()> {
        // 截断优先于成功终止（§15.6）：任何厂商的 length/max_tokens 停止都不落库。
        if self.vendor_stop.is_none() && util::length_stop(value) {
            self.vendor_stop = Some("length".to_string());
        }
        // 业务错误：顶层 error / last_error。**llj 每帧都带 "last_error": {}**
        //（空对象=无错误，探针 resp_lljdirect.json 三帧全带）——空对象/空串
        // 不是错误，此前按「非 null 即错误」把 llj 每一帧都判成 Forbidden
        //（r30–r32 真机「当前账号无权使用该模型」的真凶）。
        // r2-P0-4：两个字段**各自独立判空**再择取——原 `.or_else` 链会被
        // `error={}` 短路，同帧非空 `last_error` 被空占位遮住，失败轮次按
        // 成功落库。缺席/null/空对象/空白串之外的非空形状（数字/布尔/数组）
        // 一律按真实错误处理。
        let candidate = real_error_field(value.get("error"))
            .or_else(|| real_error_field(value.get("last_error")));
        if let Some(error) = candidate {
            // r3-P0：显示用码走码表白名单（不合形状=不附码）；**归类**用原文
            //（原文只进本地白名单归类，内容永不透出）。
            let (code, classified) = scoped_code(Some(error), value);
            self.business_error = true;
            // r5-P1：本帧既无可显示码也无可归类候选 → 保留既有结果（跨帧
            // 不降级）；有显示码才更新 raw_code；归类回落到既有分类再回落
            // Forbidden（本帧带显示码但不可归类时也不把 AuthExpired 降级）。
            if !code.is_empty() {
                self.raw_code = code;
            }
            self.error = Some(classified.or(self.error).unwrap_or(WebErrorKind::Forbidden));
            return Ok(());
        }

        let status = value.get("status").and_then(Value::as_str).unwrap_or("");
        if status == "error" {
            let (code, classified) = scoped_code(None, value);
            self.business_error = true;
            // r2-R-M / r3-P0：status=error 也可读独立的受限码字段；缺码保留
            // Forbidden 固定分类；message 内容永不透出。跨帧语义同上。
            if !code.is_empty() {
                self.raw_code = code;
            }
            self.error = Some(classified.or(self.error).unwrap_or(WebErrorKind::Forbidden));
            return Ok(());
        }
        if status == "finish" {
            self.finished = true;
        }

        let Some(parts) = value.get("parts").and_then(Value::as_array) else {
            return Ok(());
        };
        for part in parts {
            let logic_id = part
                .get("logic_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let part_status = part.get("status").and_then(Value::as_str).unwrap_or("");
            let Some(content) = part.get("content").and_then(Value::as_array) else {
                continue;
            };
            for block in content {
                let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "text" | "code" | "execution_output" => {
                        let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                        self.push_segment(&logic_id, false, text, part_status, on_text);
                    }
                    "think" | "tool_result" | "quote_result" => {
                        let text = block.get("think").and_then(Value::as_str).unwrap_or("");
                        self.push_segment(&logic_id, true, text, part_status, on_reasoning);
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// `part_status == "init"`：增量；`"finish"`：权威全文（去重后推送）。
    fn push_segment(
        &mut self,
        logic_id: &str,
        reasoning: bool,
        text: &str,
        part_status: &str,
        callback: &Arc2,
    ) {
        if text.is_empty() {
            return;
        }
        let key = format!("{logic_id}:{reasoning}");
        if part_status == "finish" {
            let Some((_, emitted)) = self.segments.get(&key) else {
                // 只有 finish 帧（首帧即全文）：直接推送全文。
                self.segments.insert(key, (reasoning, text.to_string()));
                self.emit(reasoning, text, callback);
                return;
            };
            // 已经推过增量：只补权威全文的剩余后缀；不一致时不重复推送。
            if let Some(suffix) = text.strip_prefix(emitted.as_str()) {
                if !suffix.is_empty() {
                    let entry = self.segments.get_mut(&key).unwrap();
                    entry.1.push_str(suffix);
                    self.emit(reasoning, suffix, callback);
                }
            }
            return;
        }
        let entry = self
            .segments
            .entry(key)
            .or_insert_with(|| (reasoning, String::new()));
        entry.1.push_str(text);
        self.emit(reasoning, text, callback);
    }

    fn emit(&mut self, reasoning: bool, text: &str, callback: &Arc2) {
        if reasoning {
            self.reasoning
                .get_or_insert_with(String::new)
                .push_str(text);
        } else {
            self.emitted.push_str(text);
        }
        callback(text);
    }
}

/// 两种回调共用的小别名（避免在方法签名里写两遍完整类型）。
type Arc2 = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

/// 单个错误字段的真实性判据（r2-P0-4）：缺席 / null / 空对象（llj 空占位）
/// / 空白串 = 无错误；其余任何非空形状（对象/字符串/数字/布尔/数组）都按
/// 真实错误处理——未识别的非空形状宁可协议失败，也不静默吞掉。
fn real_error_field(field: Option<&Value>) -> Option<&Value> {
    match field {
        None | Some(Value::Null) => None,
        Some(value) if value.as_object().is_some_and(|map| map.is_empty()) => None,
        Some(Value::String(text)) if text.trim().is_empty() => None,
        Some(value) => Some(value),
    }
}

/// 错误帧的码候选（r4-P1）：显示与归类**各自独立**取第一个可用候选——
/// 缺席/null/错型/空串候选跳过继续找下一键（不遮蔽），嵌套字段优先、顶层
/// 兜底（嵌套错误无码时仍能读到 `status=error` 帧的顶层码）。返回
///（显示值【已过 KNOWN_VENDOR_CODES 码表】，归类原文【永不透出】）。
/// 错误帧的码候选（r4-P1 / r5-P1）：显示与归类**各自独立**取第一个可用
/// 候选——缺席/null/错型/空串候选跳过继续找（不遮蔽）；嵌套字段优先、顶层
/// 兜底。显示走 KNOWN_VENDOR_CODES 码表；**归类继续查到首个可识别类别**
///（不可归类的候选——如 "unknown"——不终止查找，也不让后续有效分类被遮蔽）。
/// 返回（显示值，本帧归类结果）。
fn scoped_code(error: Option<&Value>, top: &Value) -> (String, Option<WebErrorKind>) {
    let mut display = String::new();
    let mut classified: Option<WebErrorKind> = None;
    for scope in [error, Some(top)].into_iter().flatten() {
        for key in ["error_code", "code"] {
            let Some(value) = scope.get(key) else {
                continue;
            };
            let raw = match value {
                Value::String(text) if !text.is_empty() => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None, // 缺席/null/错型/空串 → 尝试下一候选
            };
            let Some(raw) = raw else { continue };
            if display.is_empty() {
                display = util::sanitize_vendor_code(value);
            }
            if classified.is_none() {
                classified = util::classify_code(&raw);
            }
        }
    }
    (display, classified)
}

/// 官方 app `kn.l3.b`（2026-12-06 反编译）：毫秒串删掉倒数第 2 位，把剩余
/// 数字的和 % 10 插回该位——服务端按此格式校验 X-Timestamp（纯毫秒 40012，
/// 手机/PC 双网络探针实证；该串同时是 X-Sign 的输入）。
fn mangle_timestamp(millis: i64) -> String {
    let s = millis.to_string();
    let n = s.len();
    if n < 2 {
        return s;
    }
    let mut chars: Vec<char> = s.chars().collect();
    chars.remove(n - 2);
    let sum: u32 = chars.iter().filter_map(|c| c.to_digit(10)).sum();
    chars.insert(n - 2, char::from_digit(sum % 10, 10).unwrap_or('0'));
    chars.into_iter().collect()
}

/// 设备 id 必须 32 位十六进制（app 自铸 = UUID 去横线**大写**；web 签发的
/// 用户 token 绑定**小写** id——服务端按绑定值**区分大小写**校验，手机探针
/// 实证：JWT claim 原样 200 / 大写化 401，见 §33.6）。清洗只验格式、
/// **保留原样大小写**；只接受紧凑 32 位十六进制或标准 UUID（36 位）两种
/// 输入，其余（含旧版合成值、任意位置塞横线的串）一律丢弃。
fn normalize_device_id(raw: String) -> Option<String> {
    let trimmed = raw.trim();
    let compact = match trimmed.len() {
        32 => trimmed.to_string(),
        36 => trimmed.chars().filter(|c| *c != '-').collect(),
        _ => return None,
    };
    if compact.len() == 32 && compact.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(compact)
    } else {
        None
    }
}

/// 兜底设备 id：从凭据根凭据派生（每账号稳定、跨重启不变，格式合 32hex）。
fn fallback_device_id(credential: &WebCredential, token: &str) -> String {
    let seed = credential
        .get("refresh_token")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(token);
    util::md5_hex(seed.as_bytes()).to_ascii_uppercase()
}

/// 设备 id 逐来源校验后按优先级取值（r1-P1-3）：已存凭据字段 >
/// access JWT 声明 > 派生；无效来源（空串/坏格式）不遮蔽后续有效来源。
fn device_id_for(credential: &WebCredential, token: &str) -> String {
    let stored = credential
        .get("device_id")
        .and_then(|value| normalize_device_id(value.to_string()));
    let claimed = util::jwt_claim(token, "device_id")
        .and_then(|value| normalize_device_id(value.to_string()));
    stored
        .or(claimed)
        .unwrap_or_else(|| fallback_device_id(credential, token))
}

/// 游客聊天材料（§33.6 定案）：web 登录签发的 token 对聊天/目录已失效
/// （40102），发送与目录改用 app 协议铸造的**游客 token**（免登录，探针
/// 实证 200）。按凭据指纹进程级缓存；失效（过期/401）由调用方清除重铸。
#[derive(Clone, Debug)]
struct GuestMaterial {
    token: String,
    /// 访客 access_token 的 JWT exp（unix 秒）；None = 未知。
    exp: Option<i64>,
    /// 缓存写入时刻（unix 秒）：exp 未知时按此保守计时。
    cached_at: i64,
}

/// 游客 token 视为临期的提前量：到期前 60s 一律重铸，避免发送中途过期。
const GUEST_EXPIRY_MARGIN: i64 = 60;
/// exp 未知时的保守复用期（1 小时）。
const GUEST_UNKNOWN_TTL: i64 = 3600;

fn guest_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, GuestMaterial>> {
    static GUESTS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, GuestMaterial>>,
    > = std::sync::OnceLock::new();
    GUESTS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn guest_usable(material: &GuestMaterial, now: i64) -> bool {
    match material.exp {
        Some(exp) => exp > now + GUEST_EXPIRY_MARGIN,
        None => now < material.cached_at + GUEST_UNKNOWN_TTL,
    }
}

/// 从 `user-api/guest/access` 响应解析游客材料（status=0 →
/// result.access_token；exp 取 JWT exp）。
fn parse_guest_material(value: &Value) -> Option<GuestMaterial> {
    if value.get("status").and_then(Value::as_i64) != Some(0) {
        return None;
    }
    let result = value
        .get("result")
        .filter(|data| !data.is_null())
        .or_else(|| value.get("data").filter(|data| !data.is_null()))?;
    let token = util::str_at(result, &["access_token"])?.to_string();
    if token.len() < 20 {
        return None;
    }
    let exp = util::jwt_exp(&token);
    Some(GuestMaterial {
        token,
        exp,
        cached_at: now_secs(),
    })
}

fn clear_guest_cache(credential: &WebCredential) {
    if let Ok(mut map) = guest_cache().lock() {
        map.remove(&credential.fingerprint());
    }
}

/// 游客铸造的完整 URL（单一出处，测试钉住探针实证值）。
fn guest_access_url() -> String {
    format!("{BASE}{GUEST_ACCESS_PATH}")
}

/// 取可用的游客聊天 token：命中缓存（未临期）直接复用，否则铸造并缓存。
async fn ensure_guest_chat(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<GuestMaterial> {
    let key = credential.fingerprint();
    let now = now_secs();
    if let Ok(map) = guest_cache().lock() {
        if let Some(material) = map.get(&key) {
            if guest_usable(material, now) {
                return Ok(material.clone());
            }
        }
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .post(guest_access_url())
        .headers(headers(credential, "", false)?)
        .json(&json!({}))
        .send_with_cancel(cancel)
        .await?;
    let value = util::read_json(response, "智谱清言游客接入", 32 * 1024).await?;
    let material = parse_guest_material(&value).ok_or_else(|| LlmError::Web {
        kind: WebErrorKind::Unavailable,
        message: "智谱清言游客接入响应缺少 access_token".to_string(),
    })?;
    if let Ok(mut map) = guest_cache().lock() {
        map.insert(key, material.clone());
    }
    Ok(material)
}

/// 请求侧 Cookie 只发有端点证据的会话 cookie：`acw_tc`（阿里云 WAF 会话
/// cookie，2026-12-06 Edge 原始包实锤官网发送携带）。凭据 cookie 字段可能
/// 是登录期整串快照（含 chatglm_token 等鉴权 cookie）——整串转发会在 token
/// 轮换后发出两代鉴权材料（r1-P1-1），这里按精确名过滤，其余一律不发。
fn session_cookie(credential: &WebCredential) -> Option<String> {
    let raw = credential.get("cookie")?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix("acw_tc=") {
            if !value.trim().is_empty() {
                return Some(format!("acw_tc={}", value.trim()));
            }
        }
    }
    None
}

fn headers(
    credential: &WebCredential,
    token: &str,
    stream: bool,
) -> Result<reqwest::header::HeaderMap> {
    // 官方 app（HeaderInterceptor/x0.a）形状：时间戳先变形，签名串与头一致；
    // nonce 16hex 无横线已实证可用（backend2 变体 200）。
    let timestamp = mangle_timestamp(now_millis());
    let nonce = util::random_hex(16);
    let sign = util::md5_hex(format!("{timestamp}-{nonce}-{SIGN_SECRET}").as_bytes());
    let device = device_id_for(credential, token);
    let user_agent = UA.replace("{device}", &device);
    let request_id = util::random_hex(16);
    // 官方 app 语义：token 为空时**不发** authorization（游客铸造请求无
    // token；空 Bearer 会被拒）。
    let authorization = if token.is_empty() {
        String::new()
    } else {
        format!("Bearer {token}")
    };
    let mut pairs: Vec<(&str, &str)> = vec![
        (
            "accept",
            if stream {
                "text/event-stream"
            } else {
                "application/json, text/plain, */*"
            },
        ),
        ("user-agent", &user_agent),
        ("x-app-fr", "default"),
        ("x-app-platform", "android"),
        ("x-app-version", APP_VERSION_CODE),
        ("x-device-id", &device),
        ("x-exp-groups", EXP_GROUPS),
        ("x-request-id", &request_id),
        ("x-timestamp", &timestamp),
        ("x-nonce", &nonce),
        ("x-sign", &sign),
        ("authorization", &authorization),
    ];
    if token.is_empty() {
        pairs.retain(|(k, _)| *k != "authorization");
    }
    if stream {
        pairs.push(("content-type", "application/json"));
    }
    // 官网发送请求携带会话 cookie（2026-12-06 Edge 原始包实锤：
    // `cookie: acw_tc=…`）。凭据 cookie 字段可能是登录期整串快照——按
    // session_cookie 精确名过滤只发 acw_tc，鉴权 cookie 不发（token 轮换后
    // 快照即旧代材料，r1-P1-1）；无 acw_tc 时**不发空头**。
    let session = session_cookie(credential);
    if let Some(cookie) = &session {
        pairs.push(("cookie", cookie.as_str()));
    }
    Ok(util::header_map(&pairs))
}

/// 手机验证码登录（方案 B）错误分类。IPC 层经 DTO 映射，文案在 React 层；
/// Rust 侧不携带上游原文（脱敏红线）。
#[derive(Debug, Clone)]
pub enum GlmPhoneLoginError {
    CodeIncorrect,
    CodeExpired,
    RateLimited {
        retry_after_sec: Option<u32>,
    },
    ChallengeRequired,
    Network,
    Protocol,
    /// 归属核实未通过。载荷是**固定诊断标记**（`verify_*`/`id_mismatch` 等，
    /// 必要时带 HTTP 状态数字）——不含 token/号码等敏感值，IPC 原样透传，
    /// 供现场定位核实链哪一步失败（2026-12-06 真机「无法确认清言账号」排查）。
    UnverifiedAccount(String),
}

/// app 手机验证码凭据的来源标记（`login_source` 字段；普通会话账号/游客
/// 分流与 runtime 判据共用）。
pub const GLM_PHONE_LOGIN_SOURCE: &str = "glm_phone_app";

/// 是否 app 手机验证码登录铸造的凭据。
pub fn is_phone_credential(credential: &WebCredential) -> bool {
    credential.vendor().is_ok_and(|v| v == WebVendor::Glm)
        && credential.fields.get("login_source").map(String::as_str) == Some(GLM_PHONE_LOGIN_SOURCE)
}

/// 手机号归一：只接受 11 位 ASCII 数字且首位 1（中国大陆号码；宿主与 UI
/// 校验同规则）。
fn normalize_phone(phone: &str) -> Option<String> {
    let phone = phone.trim();
    (phone.len() == 11 && phone.chars().all(|c| c.is_ascii_digit()) && phone.starts_with('1'))
        .then(|| phone.to_string())
}

/// 验证码归一：纯 ASCII 数字（长度由上游响应实测裁决）。
fn normalize_captcha(code: &str) -> Option<String> {
    let code = code.trim();
    (!code.is_empty() && code.chars().all(|c| c.is_ascii_digit())).then(|| code.to_string())
}

/// app 手机登录请求的公共头：headers() 已按「有效 device_id 优先于 JWT 声明」
/// 取设备 id，临时凭据只带 device_id 字段时即为发送值（两请求逐字节同值）。
fn phone_headers(device_id: &str, token: &str) -> Result<reqwest::header::HeaderMap> {
    let mut fields = std::collections::BTreeMap::new();
    fields.insert("device_id".to_string(), device_id.to_string());
    let credential = WebCredential::new(WebVendor::Glm, fields);
    headers(&credential, token, false)
}

/// `phone_login` 的 `result` 解析（探针实证形状：嵌套对象，三键齐全）。
/// 缺 access/空值/控制字符 → Protocol；缺 user_id → UnverifiedAccount。
fn parse_phone_login_result(
    result: &Value,
) -> std::result::Result<(String, Option<String>, String), GlmPhoneLoginError> {
    let access = util::str_at(result, &["access_token"])
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or(GlmPhoneLoginError::Protocol)?;
    if access.chars().any(|c| c.is_control()) {
        return Err(GlmPhoneLoginError::Protocol);
    }
    let user_id = util::str_at(result, &["user_id"])
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| GlmPhoneLoginError::UnverifiedAccount("no_user_id".into()))?;
    let refresh = util::str_at(result, &["refresh_token"])
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    Ok((access.to_string(), refresh, user_id.to_string()))
}

/// 业务 envelope 的统一读法：`status==0` 成功；`message` 参与错误分类。
/// 探针实证（2026-12-06）：login_captcha 成功 `{"status":0,...}`；400 的
/// invalid param 在校验参数阶段拦截，短信未下发。
fn phone_envelope_status(value: &Value) -> i64 {
    value.get("status").and_then(Value::as_i64).unwrap_or(-1)
}

/// 发送短信验证码（`user-api/user/login_captcha`）。
///
/// body 依官方 app `pp.d.j()` + 探针实证（2026-12-06）：`phone_code` 为**空
/// 串**（"+86"/"86"/`86` 数字均 400 invalid param）；`oaid`/`rid` 空串可过。
pub async fn send_login_captcha(
    phone: &str,
    device_id: &str,
) -> std::result::Result<(), GlmPhoneLoginError> {
    let Some(phone) = normalize_phone(phone) else {
        return Err(GlmPhoneLoginError::Protocol);
    };
    if normalize_device_id(device_id.to_string()).is_none() {
        return Err(GlmPhoneLoginError::Protocol);
    }
    let body = json!({
        "phone": phone,
        "phone_code": "",
        "rid": "",
        "ismobile": 1,
        "tm": "android",
        "oaid": "",
        "X-App-Fr": "default",
    });
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| GlmPhoneLoginError::Network)?;
    let headers = phone_headers(device_id, "").map_err(|_| GlmPhoneLoginError::Protocol)?;
    let response = client
        .post(format!("{BASE}/chatglm/user-api/user/login_captcha"))
        .headers(headers)
        .json(&body)
        .send()
        .await
        .map_err(|_| GlmPhoneLoginError::Network)?;
    let value = match phone_read_json(response).await {
        Ok(value) => value,
        Err(error) => return Err(error),
    };
    match phone_envelope_status(&value) {
        0 => Ok(()),
        status => Err(phone_classify_error(status)),
    }
}

/// 手机验证码登录（`user-api/user/phone_login`），铸出 app 类可聊天 token。
///
/// 探针实证（2026-12-06，真号全链）：`result` 是**嵌套对象**，含
/// `access_token`（JWT 363 字节）+ `refresh_token` + `user_id`；归属经
/// `user/info`（`result._id` 与 `user_id` 同源一致，`phone` 尾号可核对）。
/// `phone_code`/`phone_country`/`ffr` 空串可过（同 login_captcha）。
pub async fn phone_login(
    phone: &str,
    code: &str,
    device_id: &str,
) -> std::result::Result<WebCredential, GlmPhoneLoginError> {
    let Some(phone) = normalize_phone(phone) else {
        return Err(GlmPhoneLoginError::Protocol);
    };
    let Some(code) = normalize_captcha(code) else {
        return Err(GlmPhoneLoginError::Protocol);
    };
    if normalize_device_id(device_id.to_string()).is_none() {
        return Err(GlmPhoneLoginError::Protocol);
    }
    let body = json!({
        "phone": phone,
        "captcha": code,
        "phone_code": "",
        "phone_country": "",
        "ismobile": 1,
        "tm": "android",
        "oaid": "",
        "X-App-Fr": "default",
        "ffr": "",
    });
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| GlmPhoneLoginError::Network)?;
    let headers = phone_headers(device_id, "").map_err(|_| GlmPhoneLoginError::Protocol)?;
    let response = client
        .post(format!("{BASE}/chatglm/user-api/user/phone_login"))
        .headers(headers)
        .json(&body)
        .send()
        .await
        .map_err(|_| GlmPhoneLoginError::Network)?;
    let value = phone_read_json(response).await?;
    if phone_envelope_status(&value) != 0 {
        return Err(GlmPhoneLoginError::Protocol);
    }
    let result = value.get("result").cloned().unwrap_or(Value::Null);
    let (access, refresh, user_id) = parse_phone_login_result(&result)?;
    let mut fields = std::collections::BTreeMap::new();
    fields.insert("access_token".to_string(), access.clone());
    if let Some(refresh) = &refresh {
        fields.insert("refresh_token".to_string(), refresh.clone());
    }
    fields.insert("device_id".to_string(), device_id.to_string());
    fields.insert("user_id".to_string(), user_id.to_string());
    fields.insert(
        "login_source".to_string(),
        GLM_PHONE_LOGIN_SOURCE.to_string(),
    );
    let mut credential = WebCredential::new(WebVendor::Glm, fields);
    credential.expires_at = util::jwt_exp(&access);
    credential.updated_at = now_secs();
    // 独立归属核实（r1-P0-1）：`user/info` 以新 access + 同一设备 id 请求，
    // 必须——业务成功、明确非游客、规范 ID 与登录响应一致、且 `result.phone`
    // 掩码与提交号码一致（2026-12-06 晚实证：phone 是掩码 `###****####`，
    // 前3后4——r1 设计「返回全号」前提证伪，r26/r28 真机 phone_mismatch 即此）。
    // 不用 verify_for_login 的宽松 Ok(false)/Ok(true) 两态——任一证据缺失
    // 或冲突都拒绝铸造（token 只在内存，保存 CAS 之前即失败）。
    let info = match fetch_user_info(&credential, None, false).await {
        Ok(Some(info)) => info,
        // 401 = 服务端判定 token 与设备绑定不符（2026-12-06 PC 实证：换
        // x-device-id 即 40102）；其余 HTTP 失败带上状态数字便于定位。
        Ok(None) => {
            return Err(GlmPhoneLoginError::UnverifiedAccount(
                "verify_http_401".into(),
            ));
        }
        Err(LlmError::BadStatus { status, .. }) => {
            return Err(GlmPhoneLoginError::UnverifiedAccount(format!(
                "verify_http_{status}"
            )));
        }
        Err(_) => {
            return Err(GlmPhoneLoginError::UnverifiedAccount("verify_http".into()));
        }
    };
    if !verify_identity_response(&info)
        .map_err(|_| GlmPhoneLoginError::UnverifiedAccount("verify_bad_response".into()))?
    {
        return Err(GlmPhoneLoginError::UnverifiedAccount(
            "verify_not_account".into(),
        ));
    }
    let data = info
        .get("result")
        .filter(|d| !d.is_null())
        .or_else(|| info.get("data").filter(|d| !d.is_null()));
    // r2-P1-d：手机核实要求**明确非游客**——实测权威字段 `is_guest:false`
    // 必须在场且为 false；guest 标志缺席时「凭 ID 通过」的兼容语义
    //（verify_identity_response，旧网页链路沿用）不适用于本路径。
    if data
        .and_then(|d| d.get("is_guest"))
        .and_then(Value::as_bool)
        != Some(false)
    {
        return Err(GlmPhoneLoginError::UnverifiedAccount(
            "guest_flag_missing".into(),
        ));
    }
    if canonical_glm_account_id(data).as_deref() != Some(user_id.as_str()) {
        return Err(GlmPhoneLoginError::UnverifiedAccount("id_mismatch".into()));
    }
    let info_phone = data
        .and_then(|d| d.get("phone"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if !phone_mask_matches(info_phone, &phone) {
        return Err(GlmPhoneLoginError::UnverifiedAccount(
            "phone_mismatch".into(),
        ));
    }
    Ok(credential)
}

/// 掩码号码一致性（r2-P1-d 钉形状）：实测 user/info 掩码是 CN 手机号
/// `###****####`——总长 11、第 0–2 位与第 7–10 位是**与提交号逐位一致**
/// 的明文，第 3–6 位恰为 4 个 `*`。全号、全星、星数/位置不符、可见位
/// 与提交号不一致都拒绝——掩码是 **token 所属账号**的属性，形状+可见位
/// 一致即证明「验证码核对的账号就是返回凭据的账号」。掩码形状变化时
/// （新证据）再放宽，不预设兼容。
fn phone_mask_matches(masked: &str, phone: &str) -> bool {
    masked.len() == 11
        && phone.len() == 11
        && masked.chars().enumerate().all(|(index, masked_char)| {
            if (3..7).contains(&index) {
                masked_char == '*'
            } else {
                masked_char == phone.as_bytes()[index] as char
            }
        })
}

/// 手机登录响应的严格读取：HTTP 非 2xx / 超限 / 非 JSON 一律归分类错误，
/// 上游原文不外传（只保留 HTTP 状态用于 429 判定）。
async fn phone_read_json(
    response: reqwest::Response,
) -> std::result::Result<Value, GlmPhoneLoginError> {
    let status = response.status();
    if !status.is_success() {
        let retry_after = status
            .as_u16()
            .eq(&429)
            .then(|| {
                response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .and_then(|sec| u32::try_from(sec).ok())
            })
            .flatten();
        if status.as_u16() == 429 {
            return Err(GlmPhoneLoginError::RateLimited {
                retry_after_sec: retry_after,
            });
        }
        return Err(GlmPhoneLoginError::Network);
    }
    let body = match sse::read_body_strict(response, "智谱清言手机登录", 64 * 1024).await {
        Ok(body) => body,
        Err(_) => return Err(GlmPhoneLoginError::Network),
    };
    serde_json::from_str::<Value>(&body).map_err(|_| GlmPhoneLoginError::Protocol)
}

/// 业务码 → 错误分类（探针只实证了成功与 invalid param 两态；未知码一律
/// Protocol，不臆造枚举——挑战/错误码细分等真响应回填后收紧）。
fn phone_classify_error(_status: i64) -> GlmPhoneLoginError {
    // 探针只实证了成功与 invalid param 两态；未知业务码一律 Protocol，
    // 挑战/错误码细分等真响应回填后收紧。
    GlmPhoneLoginError::Protocol
}

/// 用 refresh token 换 access token（轮换后的 refresh 一并返回）。
pub async fn refresh(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<WebCredential> {
    let refresh_token = credential.require("refresh_token", "refresh token")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .post(format!("{BASE}/chatglm/user-api/user/refresh"))
        .headers(headers(credential, refresh_token, false)?)
        .json(&json!({}))
        .send_with_cancel(cancel)
        .await?;
    // 厂商标签带阶段名（2026-12-05）：聊天发送与凭据续期共用同一套错误
    // 文案格式，真机「HTTP 400, code=40012」无法区分失败端点——续期侧
    // 显式标注，用户可见文案即能定位阶段。
    let value = util::read_json(response, "智谱清言续期", 64 * 1024).await?;
    let status = value.get("status").and_then(Value::as_i64).unwrap_or(-1);
    if status != 0 {
        // 只有已知的鉴权失败码才按失效处理；未知业务码保留凭据并报不可用。
        let kind = util::classify_code(&status.to_string())
            .filter(|kind| matches!(kind, WebErrorKind::AuthExpired))
            .unwrap_or(WebErrorKind::Unavailable);
        return Err(LlmError::Web {
            kind,
            message: "智谱清言刷新登录态失败，请稍后重试或重新登录".to_string(),
        });
    }
    let result = value.get("result").cloned().unwrap_or(Value::Null);
    if result
        .get("is_guest")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(LlmError::Web {
            kind: WebErrorKind::AuthExpired,
            message: "智谱清言当前是游客态，请登录后再用".to_string(),
        });
    }
    let access = util::str_at(&result, &["access_token"]).ok_or_else(|| LlmError::Web {
        kind: WebErrorKind::Unavailable,
        message: "智谱清言刷新响应缺少 access_token".to_string(),
    })?;
    let mut next = credential.clone();
    next.fields
        .insert("access_token".to_string(), access.to_string());
    if let Some(refresh) = util::str_at(&result, &["refresh_token"]) {
        next.fields
            .insert("refresh_token".to_string(), refresh.to_string());
    }
    // 账号标识在续期中的归属核对（r2-P1/r3-P1）：登录期回填的 user_id 来自
    // user/info 的规范 ID，刷新响应的 user_id 是另一字段（与 JWT uid 对应，
    // 协议记录 glm.md），同账号异字段不能文本比对。已存非空 user_id 时：
    // 刷新字段**缺失/为空/不同**都要用**新令牌**向 user/info 核实规范 ID
    // （r3-P1：响应省略 user_id 不能绕过核实，否则 A 账号的目录键可能收进
    // B 账号的令牌）；核实失败或指向另一账号一律拒绝发布（旧凭据原样保留，
    // 调用方按失败处理）。
    let refresh_uid = util::str_at(&result, &["user_id"])
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let current_uid = next
        .fields
        .get("user_id")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    match (refresh_uid, current_uid) {
        (Some(new_uid), None) => {
            next.fields.insert("user_id".to_string(), new_uid);
        }
        (refresh_uid, Some(current)) => {
            if refresh_uid.as_deref() != Some(current.as_str()) {
                let mut probe = next.clone();
                probe
                    .fields
                    .entry("user_id".to_string())
                    .or_insert_with(|| refresh_uid.clone().unwrap_or_default());
                // r7-P2：探针的两种失败分开归因——「确认另一账号」重试无意义
                // （MaterialIncomplete），网络/读取失败与证据不足是暂时状态
                // （RenewalBlocked，先重试）。两类都非 AuthExpired（r4-P1）：
                // 自动续期不清除，旧凭据保留，真实失效走正常 401 → AuthExpired。
                enum ProbeVerdict {
                    /// 规范账号 ID 与已存一致（核实通过）。
                    Verified,
                    /// 核实通过且规范 ID 明确不同（确认换号）。
                    Mismatch,
                    /// 网络/读取失败或证据不足（暂时无法核实）。
                    Unverified,
                }
                let verdict = match fetch_user_info(&probe, cancel, false).await {
                    Ok(Some(info)) => {
                        if !verify_identity_response(&info).unwrap_or(false) {
                            ProbeVerdict::Unverified
                        } else {
                            match canonical_glm_account_id(
                                info.get("result")
                                    .filter(|data| !data.is_null())
                                    .or_else(|| info.get("data").filter(|data| !data.is_null())),
                            ) {
                                Some(id) if id == current => ProbeVerdict::Verified,
                                Some(_) => ProbeVerdict::Mismatch,
                                None => ProbeVerdict::Unverified,
                            }
                        }
                    }
                    _ => ProbeVerdict::Unverified,
                };
                match verdict {
                    ProbeVerdict::Verified => {}
                    ProbeVerdict::Mismatch => {
                        return Err(LlmError::Web {
                            kind: WebErrorKind::MaterialIncomplete,
                            message: "智谱清言刷新响应指向另一账号，请重新登录".to_string(),
                        });
                    }
                    ProbeVerdict::Unverified => {
                        return Err(LlmError::Web {
                            kind: WebErrorKind::RenewalBlocked,
                            message: "智谱清言刷新响应暂时无法核实归属，已拒绝发布；请稍后重试，持续失败请重新登录"
                                .to_string(),
                        });
                    }
                }
                // 同一账号（异字段命名/异源 ID）：保留登录期确立的规范 user_id。
            }
        }
        (None, None) => {}
    }
    // 设备 id 发布门（r1-P1-2/P1-3）：已存有效 id 原样保留（refresh 轮换、
    // access 轮换都不跳设备）；无效/缺失时才取 access JWT 声明（须合
    // 32hex 格式），再无则冻结一次派生值（此后续期沿用，不再随 refresh
    // 轮换漂移）。坏声明不得覆盖好值。
    if normalize_device_id(
        next.fields
            .get("device_id")
            .map(|value| value.to_string())
            .unwrap_or_default(),
    )
    .is_none()
    {
        let claimed = util::jwt_claim(access, "device_id")
            .and_then(|value| normalize_device_id(value.to_string()));
        // 派生种子用轮换前的旧凭据：该账号此前一直在用的 id 连续保留。
        let frozen = claimed.unwrap_or_else(|| fallback_device_id(credential, access));
        next.fields.insert("device_id".to_string(), frozen);
    }
    next.expires_at = util::jwt_exp(access);
    next.updated_at = now_secs();
    Ok(next)
}

/// 可用模型目录。
pub async fn catalog(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Vec<WebModel>> {
    // 目录材料分流（方案 B + §33.6）：app 手机凭据用账号 token（探针实证
    // 可拉目录）；其余走游客 token（web token 对目录 40102）。游客失效
    // （401）时清缓存重铸一次再试（r1-P1-2：与聊天同语义，手动刷新不因
    // 缓存失效连续失败）；账号目录 401 只结束本次刷新。
    let account_token = if is_phone_credential(credential) {
        Some(
            credential
                .require("access_token", "access token")?
                .to_string(),
        )
    } else {
        None
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let fetch = async |client: &reqwest::Client,
                       bearer: &str,
                       cancel: Option<&tokio_util::sync::CancellationToken>|
           -> Result<reqwest::Response> {
        let response = client
            .get(format!(
                "{BASE}/chatglm/agent-api/operation/detail?tag=available_models"
            ))
            .headers(headers(credential, bearer, false)?)
            .send_with_cancel(cancel)
            .await?;
        Ok(response)
    };
    let mut bearer_token = match &account_token {
        Some(token) => token.clone(),
        None => ensure_guest_chat(credential, cancel).await?.token,
    };
    let response = fetch(&client, &bearer_token, cancel).await?;
    let response = if account_token.is_none() {
        match sse::ensure_success(response, "智谱清言").await {
            Ok(response) => response,
            Err(error)
                if matches!(
                    &error,
                    LlmError::Web {
                        kind: WebErrorKind::AuthExpired,
                        ..
                    }
                ) =>
            {
                clear_guest_cache(credential);
                let retry = ensure_guest_chat(credential, cancel).await?;
                bearer_token = retry.token;
                fetch(&client, &bearer_token, cancel).await?
            }
            Err(error) => return Err(error),
        }
    } else {
        response
    };
    let value = util::read_json(response, "智谱清言", 256 * 1024).await?;
    let models = value
        .get("result")
        .and_then(|result| result.get("models"))
        .and_then(Value::as_array)
        .ok_or_else(|| LlmError::BadResponse("智谱清言模型列表缺少 models".to_string()))?;
    // r2-P1-c：账号分支（llj）的 ChatRequestParam 不携带 selected_model/
    // chat_mode/联网字段——目录只发布有协议证据的账号默认模型
    //（result.default.non_vip，探针 resp_phone_catalog.json），不发布思考档
    // 与联网选择，避免票据展示用户选中的能力、派发时被静默忽略。
    if account_token.is_some() {
        // r3-P1-c：default.non_vip 是**必填协议字段**——缺失/错型不硬编码
        // 回落（只要 models 碰巧含该 id 就会以「证据」名义发布一个未证实
        // 的默认值），直接按目录协议失败。
        let default_id = value
            .get("result")
            .and_then(|result| result.get("default"))
            .and_then(|default| default.get("non_vip"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                LlmError::BadResponse("智谱清言账号目录缺少 default.non_vip".to_string())
            })?;
        let entry = models
            .iter()
            .find(|entry| entry.get("selected_model").and_then(Value::as_str) == Some(default_id));
        let Some(entry) = entry else {
            return Err(LlmError::BadResponse(
                "智谱清言账号目录缺少默认模型".to_string(),
            ));
        };
        let display = entry
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or(default_id);
        return Ok(vec![WebModel {
            vendor_model: default_id.to_string(),
            canonical: canonical_id(WebVendor::Glm, default_id),
            label: format!("清言 · {display}"),
            vision: false,
            files: false,
            // llj 请求固定快速档（无 chat_mode 字段）：不发布思考选择。
            thinking_levels: vec!["off".into()],
            default_thinking: None,
            web_search: false,
            context_length: 131_072,
            max_tokens: 8_192,
        }]);
    }
    let mut out = Vec::new();
    for entry in models {
        let Some(id) = entry.get("selected_model").and_then(Value::as_str) else {
            continue;
        };
        let display = entry
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or(id);
        let efforts = entry.get("reasoning_efforts").and_then(Value::as_array);
        // 2026-12-05 官网实测：reasoning_efforts 已从字符串数组变为对象数组
        // [{effort:""|"thinking"|"deep_thinking"}]；纯字符串形状保留兼容。
        // 档位归一到 RClaw 命名（glm_level，与 chat() 的 chat_mode 映射互逆）：
        // ""/off→off、thinking/low/high→high、deep_thinking/max→max；未知值
        // 不发布（chat 侧无法保证语义），并去重。
        let mut levels: Vec<String> = Vec::new();
        for value in efforts.into_iter().flatten() {
            let raw = value.as_str().map(str::to_string).or_else(|| {
                value
                    .get("effort")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
            let Some(level) = raw.as_deref().and_then(glm_level) else {
                continue;
            };
            if !levels.iter().any(|published| published == level) {
                levels.push(level.to_string());
            }
        }
        out.push(WebModel {
            vendor_model: id.to_string(),
            canonical: canonical_id(WebVendor::Glm, id),
            label: format!("清言 · {display}"),
            vision: false,
            files: false,
            thinking_levels: if levels.is_empty() {
                // 目录缺失/空档位时的回退与 glm_level 的三档规范一致（r2-P2）：
                // off/low/high/max 里的 low 与 high 在请求侧同发 thinking，
                // 发布两档是冗余且会诱导保存无法往返的历史选择。
                vec!["off".into(), "high".into(), "max".into()]
            } else {
                levels
            },
            default_thinking: None,
            web_search: true,
            context_length: 131_072,
            max_tokens: 8_192,
        });
    }
    if out.is_empty() {
        return Err(LlmError::BadResponse("智谱清言模型列表为空".to_string()));
    }
    Ok(out)
}

/// 身份校验：`user/info` 非 guest。
pub(super) async fn verify(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    waiting_for_login: bool,
) -> Result<bool> {
    match fetch_user_info(credential, cancel, waiting_for_login).await? {
        Some(value) => verify_identity_response(&value),
        None => Ok(false),
    }
}

/// 登录期校验：同 `verify`，并把账号 ID（`result._id`，旧字段 `user_id` 兜底）
/// 回填进凭据（账号指纹与目录隔离需要）。
pub(super) async fn verify_for_login(
    credential: &mut WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<bool> {
    let Some(value) = fetch_user_info(credential, cancel, true).await? else {
        return Ok(false);
    };
    if !verify_identity_response(&value)? {
        return Ok(false);
    }
    let data = value
        .get("result")
        .filter(|data| !data.is_null())
        .or_else(|| value.get("data").filter(|data| !data.is_null()));
    // 回填与续期核实必须同源（r3-P2）：统一走 canonical_glm_account_id。
    if let Some(user_id) = canonical_glm_account_id(data) {
        credential.fields.insert("user_id".to_string(), user_id);
    }
    Ok(true)
}

async fn fetch_user_info(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    waiting_for_login: bool,
) -> Result<Option<Value>> {
    let access = credential.require("access_token", "access token")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .get(format!("{BASE}/chatglm/user-api/user/info"))
        .headers(headers(credential, access, false)?)
        .send_with_cancel(cancel)
        .await?;
    let http = response.status();
    if http.as_u16() == 401 {
        return Ok(None);
    }
    if !http.is_success() {
        if waiting_for_login && http.as_u16() == 400 {
            let body = sse::read_capped_body(response, 16 * 1024).await;
            if is_prelogin_missing_identity(&body) {
                return Ok(None);
            }
        }
        return Err(LlmError::BadStatus {
            status: http.as_u16(),
            body: "upstream_error".to_string(),
        });
    }
    // 严格读正文（r3-P2）：读取失败/超限/非法 UTF-8 必须报错，不能把「读到
    // 的一半」当完整响应发布（归属核实尤其依赖这一点）。
    let body = sse::read_body_strict(response, "智谱清言", 64 * 1024).await?;
    serde_json::from_str::<Value>(&body)
        .map(Some)
        .map_err(|_| LlmError::BadResponse("智谱清言身份校验响应不可解析".to_string()))
}

/// 清言账号键是 `result._id`（Mongo 风格字母数字串；无 id/user_id/userId/uid
/// 等通用键，2026-12-05 游客+登录响应实锤），通用 `ID_KEYS` 不含 `_id`。
/// 全零占位串（r1-P2）与空串不算账号 id。
fn glm_account_id(data: Option<&Value>) -> Option<String> {
    let id = data?.get("_id")?.as_str()?.trim();
    (!id.is_empty()
        && (16..=64).contains(&id.len())
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
        && id.bytes().any(|byte| byte != b'0'))
    .then(|| id.to_string())
}

/// 规范账号 ID 提取（r3-P2）：登录回填、续期核实共用同一规则——`_id` 优先，
/// 否则第一个形态合法的通用账号键（valid_account_id 过滤），避免「登录存
/// 通用 ID、续期探针只认 _id」把同账号旧形状误判成换号。
fn canonical_glm_account_id(data: Option<&Value>) -> Option<String> {
    glm_account_id(data).or_else(|| {
        data.and_then(|data| {
            ["user_id", "userId", "id", "uid", "uin"]
                .iter()
                .find_map(|key| {
                    let candidate = data.get(*key)?;
                    super::valid_account_id(candidate).then(|| match candidate {
                        Value::String(text) => text.trim().to_string(),
                        other => other.to_string(),
                    })
                })
        })
    })
}

/// 官网 effort 原始值 → RClaw 档位名（目录发布与 chat 的 chat_mode 互逆的
/// 唯一映射，r1-P2）。未知值返回 None：目录不发布、请求不透传。
fn glm_level(raw: &str) -> Option<&'static str> {
    match raw {
        "" | "off" => Some("off"),
        "thinking" | "low" | "high" => Some("high"),
        "deep_thinking" | "max" => Some("max"),
        _ => None,
    }
}

fn verify_identity_response(value: &Value) -> Result<bool> {
    let status = value.get("status").and_then(Value::as_i64);
    match status {
        Some(0) => {
            let data = value
                .get("result")
                .filter(|data| !data.is_null())
                .or_else(|| value.get("data").filter(|data| !data.is_null()));
            if let Some(Some(true)) = data.map(super::guest_flag).transpose()? {
                return Ok(false);
            }
            if data.map(super::has_account_identity).unwrap_or(false)
                || glm_account_id(data).is_some()
            {
                Ok(true)
            } else {
                Err(LlmError::BadResponse(
                    "智谱清言身份校验响应缺少账号信息".to_string(),
                ))
            }
        }
        // 非零业务码不构成「已证明失效」，保留凭据。
        Some(_) => Err(LlmError::BadResponse(
            "智谱清言身份校验返回未知业务码".to_string(),
        )),
        None => Err(LlmError::BadResponse(
            "智谱清言身份校验响应缺少 status".to_string(),
        )),
    }
}

fn is_prelogin_missing_identity(body: &str) -> bool {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| value.get("status")?.as_i64())
        == Some(40004)
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn now_secs() -> i64 {
    now_millis() / 1000
}

#[allow(dead_code)]
fn unused(_: WebMedia, _: Instant) {}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    use super::{
        device_id_for, fallback_device_id, glm_account_id, guest_access_url, headers,
        is_phone_credential, is_prelogin_missing_identity, mangle_timestamp, normalize_captcha,
        normalize_phone, parse_guest_material, parse_phone_login_result, phone_classify_error,
        phone_envelope_status, phone_mask_matches, session_cookie, verify_identity_response,
        GlmPhoneLoginError, StreamState, WebCredential, WebVendor, EXP_GROUPS,
        GLM_PHONE_LOGIN_SOURCE,
    };
    use serde_json::json;

    #[test]
    fn glm_stream_ignores_empty_last_error_and_finishes_llj_frames() {
        // llj 每帧都带 "last_error": {}（空对象=无错误，探针 resp_lljdirect.json
        // 实证）——按「非 null 即错误」会把每一帧都判成 Forbidden（r30–r32
        // 真机「当前账号无权使用该模型」真凶）。空对象/空串必须忽略；
        // finish 帧置 finished；真实错误码仍要捕获进 raw_code。
        let on_text: crate::web::OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: crate::web::OnReasoning = std::sync::Arc::new(|_| {});
        let mut state = StreamState::default();
        state
            .apply(
                &json!({
                    "status": "init",
                    "parts": [{"id": "a", "logic_id": "a_init", "role": "", "content": [], "status": "init"}],
                    "last_error": {},
                }),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert!(!state.business_error);
        state
            .apply(
                &json!({
                    "status": "init",
                    "parts": [{"id": "a", "logic_id": "a", "role": "assistant", "status": "finish",
                               "content": [{"type": "text", "text": "你好呀"}]}],
                    "last_error": {},
                }),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert!(!state.business_error);
        assert!(state.emitted.contains("你好呀"));
        state
            .apply(
                &json!({"status": "finish", "parts": [{"status": "finish", "content": []}], "last_error": {}}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert!(state.finished && !state.business_error);

        // 真实错误帧：非空 last_error 捕获码（分类不认识 → Forbidden + 码透传）。
        let mut state = StreamState::default();
        state
            .apply(
                &json!({"status": "error", "last_error": {"error_code": "10061", "message": "x"}}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert!(state.business_error);
        assert_eq!(state.raw_code, "10061");

        // 顶层 error 空串同样忽略。
        let mut state = StreamState::default();
        state
            .apply(
                &json!({"status": "init", "parts": [], "error": ""}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert!(!state.business_error);
    }

    #[test]
    fn glm_stream_real_error_beats_empty_placeholder_in_same_frame() {
        // r2-P0-4 回归：error={} / error="" 是 llj 空占位，同帧非空
        // last_error 是真实错误——空占位不得遮蔽（原 .or_else 链会被
        // Some(空) 短路，失败轮次按成功落库）。
        let on_text: crate::web::OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: crate::web::OnReasoning = std::sync::Arc::new(|_| {});
        let frames = [
            json!({"status": "init", "parts": [], "error": {}, "last_error": {"error_code": "10061"}}),
            json!({"status": "init", "parts": [], "error": "", "last_error": {"error_code": "10061"}}),
            json!({"status": "init", "parts": [], "error": {}, "last_error": "session expired"}),
        ];
        for frame in &frames {
            let mut state = StreamState::default();
            state.apply(frame, &on_text, &on_reasoning).unwrap();
            assert!(state.business_error, "masked frame: {frame}");
            assert!(state.error.is_some());
        }

        // 未识别的非空形状（数字/布尔/数组）也算真实错误（r2-R-M）。
        for shape in [json!(42), json!(true), json!(["x"])] {
            let mut state = StreamState::default();
            state
                .apply(
                    &json!({"status": "init", "parts": [], "error": shape}),
                    &on_text,
                    &on_reasoning,
                )
                .unwrap();
            assert!(state.business_error, "non-empty shape must fail: {shape}");
        }
    }

    #[test]
    fn glm_stream_vendor_code_is_sanitized_at_adapter_boundary() {
        // r2-P0-3 回归：数字码与短标识符透传；号码形状/超长/多行/夹带
        // 其它字符的任意原文一律丢弃（vendor_code 为空，固定文案保留）。
        let on_text: crate::web::OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: crate::web::OnReasoning = std::sync::Arc::new(|_| {});

        // 数字型 error_code（此前 as_str 拿不到）。
        let mut state = StreamState::default();
        state
            .apply(
                &json!({"status": "init", "error": {"error_code": 10061}}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert_eq!(state.raw_code, "10061");

        // 已知字符串标识码照常透传并归类。
        let mut state = StreamState::default();
        state
            .apply(
                &json!({"status": "init", "error": {"code": "FRONTEND_CAPTCHA_REQUIRED"}}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert_eq!(state.raw_code, "FRONTEND_CAPTCHA_REQUIRED");
        assert!(matches!(
            state.error,
            Some(crate::web::WebErrorKind::Captcha)
        ));

        let dropped = [
            "13800138000",               // 11 位纯数字 = 手机号形状
            "10061",                     // 数字串 ≤10 位可透传（对照组）
            &"A".repeat(64),             // 超长
            "line1\nline2",              // 多行原文
            "token eyJhbGciOi.Jvks.abc", // 夹带空格/点（任意原文）
        ];
        for (index, code) in dropped.iter().enumerate() {
            let mut state = StreamState::default();
            state
                .apply(
                    &json!({"status": "init", "error": {"error_code": code}}),
                    &on_text,
                    &on_reasoning,
                )
                .unwrap();
            let expect_passthrough = index == 1;
            assert_eq!(
                state.raw_code.is_empty(),
                !expect_passthrough,
                "code[{index}]={code} passthrough={}",
                state.raw_code
            );
            // 归类不了保留固定 Forbidden，绝不回显原文。
            if !expect_passthrough {
                assert!(matches!(
                    state.error,
                    Some(crate::web::WebErrorKind::Forbidden)
                ));
            }
        }

        // status=error 分支：显示码走白名单（非枚举字符串不透传→空），
        // 但**分类**用原文保留（r3-P0：收紧显示不丢 AuthExpired/限流语义）。
        let mut state = StreamState::default();
        state
            .apply(
                &json!({"status": "error", "error_code": "rate_limited"}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert!(state.raw_code.is_empty());
        assert!(matches!(
            state.error,
            Some(crate::web::WebErrorKind::RateLimited)
        ));

        let mut state = StreamState::default();
        state
            .apply(&json!({"status": "error"}), &on_text, &on_reasoning)
            .unwrap();
        assert!(state.business_error);
        assert!(state.raw_code.is_empty());
        assert!(matches!(
            state.error,
            Some(crate::web::WebErrorKind::Forbidden)
        ));
    }

    #[test]
    fn glm_stream_rejected_code_never_reaches_user_error() {
        // r3-P0 端到端：被拒形状的厂商码走完整链（apply → WebReply →
        // into_outcome → business_message）后，用户可见错误**不含**该值，
        // 只保留固定分类文案。
        let on_text: crate::web::OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: crate::web::OnReasoning = std::sync::Arc::new(|_| {});
        for code in [
            "tok abc-123",
            "13800138000",
            &"A".repeat(64),
            "138-0013-8000",
        ] {
            let mut state = StreamState::default();
            state
                .apply(
                    &json!({"status": "init", "error": {"error_code": code}}),
                    &on_text,
                    &on_reasoning,
                )
                .unwrap();
            let reply = crate::web::WebReply {
                text: String::new(),
                reasoning: None,
                usage: None,
                end: crate::web::StreamEnd::BusinessError,
                vendor_stop: None,
                error: state.error,
                vendor_code: (!state.raw_code.is_empty()).then_some(state.raw_code),
            };
            let message = match reply.into_outcome(WebVendor::Glm) {
                Err(crate::error::LlmError::Web { message, .. }) => message,
                other => panic!("expected Web error, got {other:?}"),
            };
            assert!(!message.contains("厂商码"), "leaked: {message}");
            assert!(!message.contains(code), "leaked code text: {message}");
        }

        // 对照组：已实证形状的码（10061）照常附进最终文案，用于排障。
        let mut state = StreamState::default();
        state
            .apply(
                &json!({"status": "init", "error": {"error_code": 10061}}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        let reply = crate::web::WebReply {
            text: String::new(),
            reasoning: None,
            usage: None,
            end: crate::web::StreamEnd::BusinessError,
            vendor_stop: None,
            error: state.error,
            vendor_code: (!state.raw_code.is_empty()).then_some(state.raw_code),
        };
        let message = match reply.into_outcome(WebVendor::Glm) {
            Err(crate::error::LlmError::Web { message, .. }) => message,
            other => panic!("expected Web error, got {other:?}"),
        };
        assert!(message.contains("10061"), "control code missing: {message}");
    }

    #[test]
    fn glm_stream_code_candidates_skip_unusable_and_preserve_prior() {
        // r4-P1：候选优先级（不遮蔽）与跨帧保留（不降级）。
        let on_text: crate::web::OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: crate::web::OnReasoning = std::sync::Arc::new(|_| {});

        // null error_code 不遮蔽同对象里的合法 code。
        let mut state = StreamState::default();
        state
            .apply(
                &json!({"status": "init", "error": {"error_code": null, "code": "10061"}}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert_eq!(state.raw_code, "10061");

        // 嵌套错误无可用码：顶层 status=error 帧的码仍可读（不被提前返回跳过）。
        let mut state = StreamState::default();
        state
            .apply(
                &json!({"status": "error", "error": {"detail": 1}, "code": "40012"}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert_eq!(state.raw_code, "40012");

        // 跨帧保留：后到的无码错误帧不降级已识别的显示码与分类。
        let mut state = StreamState::default();
        state
            .apply(
                &json!({"status": "init", "error": {"error_code": 10061}}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert_eq!(state.raw_code, "10061");
        state
            .apply(
                &json!({"status": "init", "error": {"message": "boom"}}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert_eq!(state.raw_code, "10061");

        // 后到帧带新码：允许更新为更具体的值。
        state
            .apply(
                &json!({"status": "init", "error": {"error_code": "40012"}}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert_eq!(state.raw_code, "40012");

        // r5-P1：同帧不可归类候选（"unknown"）不遮蔽后续可归类候选。
        let mut state = StreamState::default();
        state
            .apply(
                &json!({"status": "init", "error": {"error_code": "unknown", "code": "rate_limited"}}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert!(state.raw_code.is_empty());
        assert!(matches!(
            state.error,
            Some(crate::web::WebErrorKind::RateLimited)
        ));

        // r5-P1：跨帧——先识别出 AuthExpired，后到的纯不可归类帧
        //（raw 非空但无显示码也无可归类）不得把分类降级为 Forbidden。
        let mut state = StreamState::default();
        state
            .apply(
                &json!({"status": "init", "error": {"error_code": "unauthorized"}}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert!(matches!(
            state.error,
            Some(crate::web::WebErrorKind::AuthExpired)
        ));
        state
            .apply(
                &json!({"status": "init", "error": {"error_code": "unknown"}}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert!(state.raw_code.is_empty());
        assert!(matches!(
            state.error,
            Some(crate::web::WebErrorKind::AuthExpired)
        ));
    }

    #[test]
    fn glm_login_headers_use_the_access_tokens_device_identity() {
        // JWT device_id claim 原样进头（§33.6：服务端按绑定值区分大小写，
        // web 签发的用户 token 绑定小写 id——大写化即 401）。
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"device_id":"3f9c2e71d84a4b5c9e0f1a2b3c4d5e6f"}"#);
        let token = format!("test.{payload}.test");
        let credential = WebCredential::new(WebVendor::Glm, Default::default());
        let headers = headers(&credential, &token, false).unwrap();
        assert_eq!(headers["x-device-id"], "3f9c2e71d84a4b5c9e0f1a2b3c4d5e6f");
        assert_eq!(
            headers["user-agent"],
            "okhttp/4.9.1 DeviceId/3f9c2e71d84a4b5c9e0f1a2b3c4d5e6f"
        );
        // 已存凭据 id 优先于 JWT 声明，同样保留原样大小写。
        let mut stored = WebCredential::new(WebVendor::Glm, Default::default());
        stored.fields.insert(
            "device_id".to_string(),
            "F9C2E71D84A4B5C9E0F1A2B3C4D5E6F1".to_string(),
        );
        let stored_headers = super::headers(&stored, &token, false).unwrap();
        assert_eq!(
            stored_headers["x-device-id"],
            "F9C2E71D84A4B5C9E0F1A2B3C4D5E6F1"
        );
    }

    #[test]
    fn glm_device_id_sources_validate_each_before_priority() {
        // r1-P1-3：坏 JWT 声明（空串/非 32hex）不得遮蔽有效已存 id。
        let mut credential = WebCredential::new(WebVendor::Glm, Default::default());
        let good = "3F9C2E71D84A4B5C9E0F1A2B3C4D5E6F";
        credential
            .fields
            .insert("device_id".to_string(), good.to_string());
        let bad_claim = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"device_id":"rclaw-web-device"}"#);
        let token = format!("test.{bad_claim}.test");
        assert_eq!(device_id_for(&credential, &token), good);
        // 坏声明 + 无已存 → 落派生（坏值被拒，不进头）。
        let empty = WebCredential::new(WebVendor::Glm, Default::default());
        assert_eq!(
            device_id_for(&empty, &token),
            fallback_device_id(&empty, &token)
        );
        // 有效 JWT 声明 + 无已存 → 声明入选。
        let good_claim = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"device_id":"3f9c2e71d84a4b5c9e0f1a2b3c4d5e6f"}"#);
        let good_token = format!("test.{good_claim}.test");
        assert_eq!(
            device_id_for(&empty, &good_token),
            "3f9c2e71d84a4b5c9e0f1a2b3c4d5e6f"
        );
        // 标准 UUID（36 位带横线）输入同样接受。
        let mut uuid_cred = WebCredential::new(WebVendor::Glm, Default::default());
        uuid_cred.fields.insert(
            "device_id".to_string(),
            "3f9c2e71-d84a-4b5c-9e0f-1a2b3c4d5e6f".to_string(),
        );
        // 标准 UUID（36 位带横线）输入同样接受，去横线后保留原样大小写。
        assert_eq!(
            device_id_for(&uuid_cred, "test-token"),
            "3f9c2e71d84a4b5c9e0f1a2b3c4d5e6f"
        );
        // 乱放横线的 36 位串拒绝（r1-P2-1：只认紧凑 32hex 与标准 UUID）。
        let mut odd_cred = WebCredential::new(WebVendor::Glm, Default::default());
        odd_cred.fields.insert(
            "device_id".to_string(),
            "3f-9c2e71d84a4b5c9e0f1a2b3c4d5e6f".to_string(),
        );
        assert_eq!(
            device_id_for(&odd_cred, "test-token"),
            fallback_device_id(&odd_cred, "test-token")
        );
    }

    #[test]
    fn glm_phone_login_result_parses_the_probe_shape() {
        // phone_login 的 result 形状（2026-12-06 真号探针实证）：嵌套对象，
        // access_token(JWT) + refresh_token + user_id 三键。
        let ok = json!({
            "access_token": "eyJhbGciOiJIUzI1NiJ9.eyJleHAiOjE5MDAwMDAwMDB9.sig",
            "refresh_token": "r".repeat(64),
            "user_id": "6600000000000000000000ab",
        });
        let (access, refresh, user_id) = parse_phone_login_result(&ok).expect("parse");
        assert!(access.starts_with("eyJ"));
        assert_eq!(refresh.as_deref().map(|r| r.len()), Some(64));
        assert_eq!(user_id.len(), 24);
        // 缺 access / 缺 user_id / 空值 / 控制字符：全部拒绝。
        let no_access =
            json!({"refresh_token": "r".repeat(64), "user_id": "6600000000000000000000ab"});
        assert!(matches!(
            parse_phone_login_result(&no_access),
            Err(GlmPhoneLoginError::Protocol)
        ));
        let no_user = json!({"access_token": "eyJhbGciOiJIUzI1NiJ9.x.y"});
        assert!(matches!(
            parse_phone_login_result(&no_user),
            Err(GlmPhoneLoginError::UnverifiedAccount(_))
        ));
        let empty = json!({"access_token": "  ", "user_id": "6600000000000000000000ab"});
        assert!(matches!(
            parse_phone_login_result(&empty),
            Err(GlmPhoneLoginError::Protocol)
        ));
    }

    #[test]
    fn glm_phone_credential_predicate_and_validation_split() {
        // app 手机凭据判定 + validate 分支：access-only 可过（refresh 可选），
        // 缺 user_id 拒绝；旧 web 登录格式（无 login_source）不受影响。
        use std::collections::BTreeMap;
        let mut fields = BTreeMap::new();
        fields.insert(
            "access_token".to_string(),
            "eyJhbGciOiJIUzI1NiJ9.a.b".to_string(),
        );
        fields.insert(
            "user_id".to_string(),
            "6600000000000000000000ab".to_string(),
        );
        fields.insert(
            "device_id".to_string(),
            "3F9C2E71D84A4B5C9E0F1A2B3C4D5E6F".to_string(),
        );
        fields.insert(
            "login_source".to_string(),
            GLM_PHONE_LOGIN_SOURCE.to_string(),
        );
        let credential = WebCredential::new(WebVendor::Glm, fields);
        assert!(is_phone_credential(&credential));
        credential.validate().expect("access-only phone credential");
        // 缺 user_id：拒绝。
        let mut broken = credential.clone();
        broken.fields.remove("user_id");
        assert!(broken.validate().is_err());
        // 旧 web 登录格式（refresh 必填）：仍是 credential_fields 分支。
        let mut legacy = WebCredential::new(WebVendor::Glm, Default::default());
        legacy
            .fields
            .insert("refresh_token".to_string(), "r".to_string());
        assert!(!is_phone_credential(&legacy));
        legacy.validate().expect("legacy credential");
    }

    #[test]
    fn glm_phone_inputs_normalize_strictly() {
        assert_eq!(
            normalize_phone(" 13061284531 ").as_deref(),
            Some("13061284531")
        );
        assert!(normalize_phone("23061284531").is_none());
        assert!(normalize_phone("1306128453").is_none());
        assert!(normalize_phone("1306128453a").is_none());
        assert_eq!(normalize_captcha(" 033994 ").as_deref(), Some("033994"));
        assert!(normalize_captcha("").is_none());
        assert!(normalize_captcha("03399a").is_none());
    }

    #[test]
    fn glm_phone_envelope_and_error_classification() {
        // envelope 读法 + 未知码不臆造枚举（挑战/细分错误码待真响应回填）。
        assert_eq!(phone_envelope_status(&json!({"status": 0})), 0);
        assert_eq!(
            phone_envelope_status(&json!({"status": 400, "message": "invalid param"})),
            400
        );
        assert!(matches!(
            phone_classify_error(400),
            GlmPhoneLoginError::Protocol
        ));
    }

    #[test]
    fn glm_guest_material_parses_the_mint_response() {
        // 游客铸造响应形状（2026-12-06 手机探针实证 resp_guest.json）：
        // status=0 + result{access_token, is_guest...}；非零 status 拒绝。
        let ok = json!({
            "status": 0,
            "result": {"access_token": "eyJhbGciOiJIUzI1NiJ9.eyJleHAiOjE5MDAwMDAwMDB9.sig",
                        "is_guest": true},
        });
        let material = parse_guest_material(&ok).expect("guest material");
        assert!(material.token.starts_with("eyJ"));
        assert!(material.exp.is_some());
        assert!(material.cached_at > 0);
        let bad = json!({"status": 40012, "message": "bad request(40012)", "result": null});
        assert!(parse_guest_material(&bad).is_none());
        let short = json!({"status": 0, "result": {"access_token": "tiny"}});
        assert!(parse_guest_material(&short).is_none());
    }

    #[test]
    fn glm_guest_access_url_is_the_probe_proven_one() {
        // 探针 A/B（2026-12-06，同头同体）：此 URL 200 status=0；
        // 多一段 user/ 的 user-api/user/guest/access 是 404——r26 真机
        // 「游客接入 HTTP 404」回归就是路径被写错，这里把实证值钉死。
        assert_eq!(
            guest_access_url(),
            "https://chatglm.cn/chatglm/user-api/guest/access"
        );
    }

    #[test]
    fn glm_phone_mask_matches_the_masked_userinfo_shape() {
        // user/info 的 phone 是掩码 ###****####（2026-12-06 晚实证）：
        // r1 设计「全号相等」前提证伪——r28 真机 phone_mismatch 即此。
        // 归属核对改为掩码一致性：掩码是 token 账号的属性，与提交号
        // 模板一致即证明同号。
        assert!(phone_mask_matches("130****4531", "13061284531"));
        assert!(!phone_mask_matches("130****4532", "13061284531"));
        assert!(!phone_mask_matches("138****4531", "13061284531"));
        // 全号回包（假设服务端改行为）不通过：模板里必须有 *。
        assert!(!phone_mask_matches("13061284531", "13061284531"));
        // 空串/缺字段（unwrap_or_default 的空值）不通过。
        assert!(!phone_mask_matches("", "13061284531"));
        // 长度不符不通过。
        assert!(!phone_mask_matches("130****453", "13061284531"));
        // r2-P1-d 形状钉死：全星（失去核对能力）、星数/位置不符、
        // 多余星都拒绝——只认实测 `###****####`。
        assert!(!phone_mask_matches("***********", "13061284531"));
        assert!(!phone_mask_matches("130*****4531", "13061284531"));
        assert!(!phone_mask_matches("13****44531", "13061284531"));
        assert!(!phone_mask_matches("130*******31", "13061284531"));
        assert!(!phone_mask_matches("******4531", "13061284531"));
    }

    #[test]
    fn glm_headers_skip_authorization_without_token() {
        // 游客铸造请求无 token：不发空 Bearer（官方 app 语义，空 Bearer 被拒）。
        let credential = WebCredential::new(WebVendor::Glm, Default::default());
        let headers = headers(&credential, "", false).unwrap();
        assert!(
            !headers.contains_key("authorization"),
            "无 token 不发 authorization"
        );
        // 发送形状其余头照常。
        assert_eq!(headers["x-app-platform"], "android");
        assert!(headers.contains_key("x-sign"));
    }

    #[test]
    fn glm_session_cookie_only_sends_acw_tc() {
        // r1-P1-1：凭据 cookie 字段是登录期整串快照（含鉴权 cookie）——
        // 请求只发 acw_tc，鉴权 cookie 一律不发（token 轮换后快照即旧代）。
        let mut credential = WebCredential::new(WebVendor::Glm, Default::default());
        credential.fields.insert(
            "cookie".to_string(),
            "chatglm_token=OLD; acw_tc=ABC123; chatglm_refresh_token=R; chatglm_user_id=U"
                .to_string(),
        );
        assert_eq!(
            session_cookie(&credential).as_deref(),
            Some("acw_tc=ABC123")
        );
        let sent = headers(&credential, "tok", true).unwrap();
        let cookie = sent["cookie"].to_str().unwrap();
        assert_eq!(cookie, "acw_tc=ABC123");
        assert!(!cookie.contains("chatglm_token"));
        // 无 acw_tc 时不发空头。
        let mut no_acw = WebCredential::new(WebVendor::Glm, Default::default());
        no_acw
            .fields
            .insert("cookie".to_string(), "chatglm_token=T".to_string());
        assert_eq!(session_cookie(&no_acw), None);
        assert!(!super::headers(&no_acw, "tok", true)
            .unwrap()
            .contains_key("cookie"));
    }

    #[test]
    fn glm_timestamp_mangle_matches_the_app_formula() {
        // 2026-12-06 手机探针实证（work_tmp/rust_probe）：删倒数第 2 位、
        // 剩余数字和 %10 插回——1765000000123 → 1765000000133。
        assert_eq!(mangle_timestamp(1_765_000_000_123), "1765000000133");
        // 单位数串原样返回（app：len<2 直接返回）。
        assert_eq!(mangle_timestamp(7), "7");
    }

    #[test]
    fn glm_headers_match_the_app_proven_waf_set() {
        // 2026-12-06 定案（反编译 + 探针矩阵）：WAF 两道规则——
        // ① X-Timestamp 必须变形格式（纯毫秒 40012）；② UA/设备 id 必须
        // app 客户端形状（Electron UA/合成 id 40004）。回归锁：app 形状
        // 头集 + 签名串与变形时间戳一致 + 不发任何客户端提示头/网页头。
        let credential = WebCredential::new(WebVendor::Glm, Default::default());
        let headers = headers(&credential, "test-token", true).unwrap();
        assert_eq!(headers["x-exp-groups"], "0");
        assert_eq!(headers["x-exp-groups"], EXP_GROUPS);
        assert_eq!(headers["x-app-platform"], "android");
        assert_eq!(headers["x-app-version"], "3060400");
        assert_eq!(headers["x-app-fr"], "default");
        let ua = headers["user-agent"].to_str().unwrap();
        assert!(ua.starts_with("okhttp/4.9.1 DeviceId/"), "UA={ua}");
        assert_eq!(ua.len(), "okhttp/4.9.1 DeviceId/".len() + 32);
        let device = headers["x-device-id"].to_str().unwrap();
        assert_eq!(device.len(), 32);
        assert!(device.chars().all(|c| c.is_ascii_hexdigit()));
        // 兜底派生路径（无 stored/claim）= app 格式大写；有 claim 时保留
        // 原样大小写（服务端按绑定值区分大小写，§33.6）。
        let ts = headers["x-timestamp"].to_str().unwrap();
        // 变形格式自洽：除去倒数第 2 位（校验位本身）的数字和 %10 == 该位。
        let digits: Vec<u32> = ts.chars().filter_map(|c| c.to_digit(10)).collect();
        let sum: u32 = digits[..digits.len() - 2].iter().sum::<u32>() + digits[digits.len() - 1];
        let second_last = digits[digits.len() - 2];
        assert_eq!(sum % 10, second_last, "ts={ts}");
        let nonce = headers["x-nonce"].to_str().unwrap();
        // random_hex(16)=16 字节=32 字符；探针实证 16/32 字符均可用（长度不校验）。
        assert_eq!(nonce.len(), 32);
        let expected_sign = crate::web::vendors::util::md5_hex(
            format!("{ts}-{nonce}-{}", super::SIGN_SECRET).as_bytes(),
        );
        assert_eq!(headers["x-sign"], expected_sign);
        // 网页语义头（app 不发）与客户端提示头全部缺席。
        for name in [
            "sec-ch-ua",
            "sec-ch-ua-mobile",
            "sec-ch-ua-platform",
            "sec-fetch-dest",
            "sec-fetch-mode",
            "sec-fetch-site",
            "accept-language",
            "app-name",
            "origin",
            "x-lang",
            "x-device-model",
            "x-device-brand",
        ] {
            assert!(!headers.contains_key(name), "app 形状不发 {name}");
        }
    }

    #[test]
    fn glm_prelogin_waits_only_for_the_observed_missing_identity_code() {
        assert!(is_prelogin_missing_identity(r#"{"status":40004}"#));
        assert!(!is_prelogin_missing_identity(r#"{"status":40001}"#));
        assert!(!is_prelogin_missing_identity(r#"{"status":40012}"#));
        assert!(!is_prelogin_missing_identity("<html>bad request</html>"));
    }

    #[test]
    fn glm_user_info_requires_an_account_in_the_result_envelope() {
        assert!(verify_identity_response(
            &json!({"status": 0, "result": {"user_id": "test-account", "is_guest": false}})
        )
        .unwrap());
        assert!(!verify_identity_response(
            &json!({"status": 0, "result": {"user_id": "test-guest", "is_guest": true}})
        )
        .unwrap());
        assert!(verify_identity_response(&json!({"status": 0, "result": {}})).is_err());
        assert!(verify_identity_response(
            &json!({"status": 0, "result": null, "data": {"user_id": "test-account"}})
        )
        .unwrap());
    }

    #[test]
    fn glm_identity_accepts_the_mongo_id_key() {
        // 2026-12-05 官网实测：账号键是 result._id（字母数字串，无通用 id 键）。
        let body = json!({
            "status": 0,
            "message": "success",
            "result": {"_id": "6543abcdef1234567890abcd", "username": "u",
                       "nickname": "昵称", "phone": "", "is_guest": false}
        });
        assert!(verify_identity_response(&body).unwrap());
        // _id 存在但游客标记为真：仍按游客拦截。
        assert!(!verify_identity_response(
            &json!({"status": 0, "result": {"_id": "6543abcdef1234567890abcd", "is_guest": true}})
        )
        .unwrap());
        assert_eq!(
            glm_account_id(Some(&json!({"_id": "6543abcdef1234567890abcd"}))).as_deref(),
            Some("6543abcdef1234567890abcd")
        );
        assert!(glm_account_id(Some(&json!({}))).is_none());
        assert!(glm_account_id(Some(&json!({"_id": "短"}))).is_none());
        assert!(glm_account_id(Some(&json!({"_id": "6543abcdef1234567890abcd!"}))).is_none());
        assert!(glm_account_id(None).is_none());
    }
}
