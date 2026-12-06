//! 智谱清言（chatglm.cn）适配器。
//!
//! 协议依据：`work_tmp/webproto/glm.md`（2026-11-30）。
//! - 走 IDE（Electron）通道头集 + `X-Sign = md5(ts-nonce-secret)`；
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
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) ????/2.0.6 Chrome/150.0.7871.250 Electron/43.6.0 Safari/537.36 Platform/ChatGLM_Win; AppVersion/2.0.6;DeviceId/{device};RefreshId/1790641614338";
/// 阿里云 WAF 判的是「头组合与本站会话环境的一致性」。第三轮曾按参考
/// 客户端（pyichiban sign.py，服务端环境）补 sec-ch-ua/Sec-Fetch/Accept-
/// Encoding/完整实验组串，用户手机（reqwest TLS+手机 IP）上反而 40012。
/// 2026-12-06 r1 评审反汇编修正：r10c exe 里 Chrome/133 三段值属于同包
/// Z.ai 适配器的头组（引用点 0x1419c74b9），清言自身构造路径
/// （0x1419c1595）只引用 `x-exp-groups` 配对值 `"0"`（长度 1），**没有**
/// sec-ch-ua 族、没有 Sec-Fetch-*，也没有自动 Accept-Encoding。按清言
/// 自身二进制引用复原后发送：x-exp-groups="0"、无客户端提示头。
const EXP_GROUPS: &str = "0";

const CHAT_PATH: &str = "/chatglm/backend-api/assistant/stream";

pub async fn chat(
    provider: &WebProvider,
    prompt: &WebPrompt,
    on_text: OnText,
    on_reasoning: OnReasoning,
) -> Result<WebReply> {
    provider.check_active()?;
    let credential = provider.credential();
    let access = credential.require("access_token", "access token")?;

    if !prompt.media.is_empty() {
        return Err(LlmError::Web {
            kind: WebErrorKind::Unavailable,
            message: "智谱清言的图片上传被 WAF 阻断（40012），当前模型不支持图片".to_string(),
        });
    }

    // 2026-12-05 官网 bundle 解码 + 抓包：chat_mode 承载思考档（快速→""、
    // 深度→"thinking"、极致→"deep_thinking"），reasoning_effort 恒 "high"。
    let effort = provider.effort().unwrap_or("");
    let chat_mode = match effort {
        "off" | "" => "",
        "max" => "deep_thinking",
        _ => "thinking",
    };

    // meta_data 对齐官网当前请求形状（2026-12-05 抓包）：无 draft_id/quote_log_id，
    // cogview.rm_label_watermark=false，reasoning_effort 恒 "high"。
    let body = json!({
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
    });

    provider.check_active()?;

    let response = provider
        .client()
        .post(format!("{BASE}{CHAT_PATH}"))
        .headers(headers(credential, access, true)?)
        .json(&body)
        .send_with_cancel(provider.cancel_ref())
        .await?;
    let response = sse::ensure_success(response, "智谱清言").await?;

    let mut state = StreamState::default();
    let outcome = sse::read_sse(response, SseLimits::default(), false, |event| {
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
    })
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
}

impl StreamState {
    fn apply(&mut self, value: &Value, on_text: &OnText, on_reasoning: &OnReasoning) -> Result<()> {
        // 截断优先于成功终止（§15.6）：任何厂商的 length/max_tokens 停止都不落库。
        if self.vendor_stop.is_none() && util::length_stop(value) {
            self.vendor_stop = Some("length".to_string());
        }
        // 业务错误：顶层 error / last_error。
        if let Some(error) = value
            .get("error")
            .filter(|error| !error.is_null())
            .or_else(|| value.get("last_error").filter(|error| !error.is_null()))
        {
            let code = error
                .get("error_code")
                .and_then(Value::as_str)
                .or_else(|| error.get("code").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            self.business_error = true;
            self.error = Some(util::classify_code(&code).unwrap_or(WebErrorKind::Forbidden));
            return Ok(());
        }

        let status = value.get("status").and_then(Value::as_str).unwrap_or("");
        if status == "error" {
            self.business_error = true;
            self.error.get_or_insert(WebErrorKind::Forbidden);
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

fn headers(
    credential: &WebCredential,
    token: &str,
    stream: bool,
) -> Result<reqwest::header::HeaderMap> {
    let timestamp = now_millis().to_string();
    let nonce = util::random_hex(16);
    let sign = util::md5_hex(format!("{timestamp}-{nonce}-{SIGN_SECRET}").as_bytes());
    let device = util::jwt_claim(token, "device_id")
        .filter(|value| !value.trim().is_empty())
        .or_else(|| credential.get("device_id").map(str::to_string))
        .unwrap_or_else(|| "rclaw-web-device".to_string());
    let user_agent = UA.replace("{device}", &device);
    let request_id = util::random_hex(16);
    let authorization = format!("Bearer {token}");
    let mut pairs: Vec<(&str, &str)> = vec![
        (
            "accept",
            if stream {
                "text/event-stream"
            } else {
                "application/json, text/plain, */*"
            },
        ),
        ("accept-language", "zh-CN"),
        ("app-name", "chatglm"),
        ("origin", BASE),
        ("user-agent", &user_agent),
        ("x-app-platform", "win"),
        ("x-app-version", "2.0.6"),
        ("x-app-fr", "default"),
        ("x-lang", "zh"),
        ("x-device-model", ""),
        ("x-device-brand", ""),
        ("x-exp-groups", EXP_GROUPS),
        ("x-device-id", &device),
        ("x-request-id", &request_id),
        ("x-timestamp", &timestamp),
        ("x-nonce", &nonce),
        ("x-sign", &sign),
        ("authorization", &authorization),
    ];
    if stream {
        pairs.push(("content-type", "application/json;charset=UTF-8"));
    }
    Ok(util::header_map(&pairs))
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
    if let Some(device) = util::jwt_claim(access, "device_id") {
        next.fields.insert("device_id".to_string(), device);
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
    let access = credential.require("access_token", "access token")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .get(format!(
            "{BASE}/chatglm/agent-api/operation/detail?tag=available_models"
        ))
        .headers(headers(credential, access, false)?)
        .send_with_cancel(cancel)
        .await?;
    let value = util::read_json(response, "智谱清言", 256 * 1024).await?;
    let models = value
        .get("result")
        .and_then(|result| result.get("models"))
        .and_then(Value::as_array)
        .ok_or_else(|| LlmError::BadResponse("智谱清言模型列表缺少 models".to_string()))?;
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
        glm_account_id, headers, is_prelogin_missing_identity, verify_identity_response,
        WebCredential, WebVendor, EXP_GROUPS,
    };
    use serde_json::json;

    #[test]
    fn glm_login_headers_use_the_access_tokens_device_identity() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"device_id":"test-login-device"}"#);
        let token = format!("test.{payload}.test");
        let credential = WebCredential::new(WebVendor::Glm, Default::default());
        let headers = headers(&credential, &token, false).unwrap();
        assert_eq!(headers["x-device-id"], "test-login-device");
    }

    #[test]
    fn glm_headers_match_the_r10c_proven_waf_set() {
        // 2026-12-06 定案：r10c 清言自身只发 x-exp-groups="0"（r1 评审反
        // 汇编——sec-ch-ua 族是同包 Z.ai 头组的常量、清言构造路径不引用）。
        // 真机记录：r10c 头集 200、第三轮头集 40012（未隔离单头影响）。
        // 回归锁：exp-groups="0" 且**不发**任何客户端提示头
        // （sec-ch-ua*/Sec-Fetch-*）。
        let credential = WebCredential::new(WebVendor::Glm, Default::default());
        let headers = headers(&credential, "test-token", true).unwrap();
        assert_eq!(headers["x-exp-groups"], "0");
        assert_eq!(headers["x-exp-groups"], EXP_GROUPS);
        for name in [
            "sec-ch-ua",
            "sec-ch-ua-mobile",
            "sec-ch-ua-platform",
            "sec-fetch-dest",
            "sec-fetch-mode",
            "sec-fetch-site",
        ] {
            assert!(!headers.contains_key(name), "r10c 清言不发 {name}");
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
