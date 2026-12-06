//! MiniMax Agent 国内站与国际站适配器。
//!
//! 协议依据：`work_tmp/webproto/minimax.md`（2026-11-30）。
//! - 每个请求都带 23 项指纹查询串 + `x-signature`（md5(ts+SALT+body)）+
//!   `yy`（md5(encodeURIComponent(path?query) + "_" + body + md5(ms) + "ooui")）；
//! - 聊天分三步：`/config` → `/agent` 取 numeric agent_id → 建 session → message；
//! - SSE 按 `type` 数值分派：6=chunk（增量）、2=整条消息（含 user 回声，必须跳过）、
//!   10=心跳；`[DONE]` 结束。

use std::time::Duration;

use serde_json::{json, Value};

use super::util::SendWithCancel as _;
use crate::error::{LlmError, Result};
use crate::provider::{OnReasoning, OnText};

use super::super::projection::WebPrompt;
use super::super::sse::{self, Control, SseLimits};
use super::super::{
    catalog::canonical_id, minimax_credential_origin, StreamEnd, WebCredential, WebErrorKind,
    WebModel, WebProvider, WebReply, WebVendor, MINIMAX_CHINA_ORIGIN,
};
use super::util;

struct Endpoints {
    api: &'static str,
    stream: &'static str,
    region: &'static str,
}

enum RequestHost {
    Api,
    Stream,
}

fn endpoints(credential: &WebCredential) -> Result<Endpoints> {
    let api = minimax_credential_origin(credential)
        .ok_or_else(|| LlmError::Config("MiniMax 登录页来源不受支持".to_string()))?;
    let (stream, region) = if api == MINIMAX_CHINA_ORIGIN {
        ("https://agent-stream.minimax.cn", "cn")
    } else {
        ("https://agent-stream.minimax.io", "en")
    };
    Ok(Endpoints {
        api,
        stream,
        region,
    })
}

const SALT: &str = "I*7Cf%WZ#S&%1RlZJ&C2";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 发送侧接受的账号 ID 判据 = 身份接口可入库的判据（r12-P1）：非零、纯数字、
/// 可解析为 u64——与 `real_user_id_value` 的字符串臂同口径。登录能入库的 ID
/// 必须能发送；此前聊天用 6–20 位页面候选口径，会把登录成功的短 ID 拒在门外。
fn sendable_real_user_id(value: &str) -> bool {
    !value.is_empty()
        && value != "0"
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<u64>().is_ok_and(|id| id > 0)
}

/// 聊天/目录发送侧的 `real_user_id` 读取（r11-P2）：缺失或无效一律
/// `MaterialIncomplete`（重试无意义、凭据保留、引导重登），绝不把哨兵 "0"
/// 送进任何消息/目录端点。
fn chat_real_user_id(credential: &WebCredential) -> Result<&str> {
    credential
        .get("real_user_id")
        .filter(|id| sendable_real_user_id(id))
        .ok_or_else(|| LlmError::Web {
            kind: WebErrorKind::MaterialIncomplete,
            message: "MiniMax 登录材料缺少账号 ID，请重新登录".to_string(),
        })
}

pub async fn chat(
    provider: &WebProvider,
    prompt: &WebPrompt,
    on_text: OnText,
    on_reasoning: OnReasoning,
) -> Result<WebReply> {
    provider.check_active()?;
    if !prompt.media.is_empty() {
        return Err(LlmError::Web {
            kind: WebErrorKind::Unavailable,
            message: "MiniMax 首版未开放附件上传".to_string(),
        });
    }
    let credential = provider.credential();
    let token = credential.require("token", "token")?;
    // r11-P2/r12-P1：`"0"` 这个哨兵只允许身份探测路径使用（fetch_identity
    // 显式传 "0"）；聊天链的 device_id/user_id 全部来自该字段——存量「只有
    // token」的旧凭据在这里直接要求重登，绝不能把 1 位 device_id 送进消息
    // 端点（message 只接受 8 位左右纯数字，实测 401）。接受判据与身份入库
    // 同口径（见 sendable_real_user_id）。
    let real_user_id = chat_real_user_id(credential)?;

    let agent_id = discover_agent(provider, token, real_user_id).await?;
    if !is_single_path_segment(&agent_id) {
        return Err(LlmError::BadResponse(
            "MiniMax 返回的 agent_id 不是合法路径段".to_string(),
        ));
    }
    let session_id = create_session(provider, token, real_user_id, &agent_id).await?;

    // 思考档三分见 model_object（2026-12-05 真机目录实测）。
    let model = model_object(
        &provider.model().vendor_model,
        provider.model().context_length,
        &provider.model().thinking_levels,
        provider.effort(),
    );
    // 官网 body 就这四键：content（纯文本）/model/turn_id/worktreeMode；
    // 无 mode、无 attachments（文档标注 optional，实测均不发）。
    let body = json!({
        "content": prompt.plain_text(),
        "turn_id": util::uuid_v4(),
        "worktreeMode": false,
        "model": model,
    });

    // 官网 message 端点**不含 agent_id 段**（2026-12-05 抓包实锤：
    // `POST {stream}/minimax-cloud/api/v1/session/{sid}/message`）；旧实现
    // 多写的 `/agent/{agent_id}` 段在真机会得到未知响应。
    let path = format!("/minimax-cloud/api/v1/session/{session_id}/message");
    let response = signed_request(
        provider,
        token,
        real_user_id,
        reqwest::Method::POST,
        RequestHost::Stream,
        &path,
        Some(&body),
        true,
    )
    .await?;
    match response.status().as_u16() {
        401 => {
            return Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: "MiniMax 登录已失效，请重新登录".to_string(),
            });
        }
        403 => {
            // 风控/权限拒绝不能证明登录失效：保留凭据，不触发清除。
            return Err(LlmError::Web {
                kind: WebErrorKind::Forbidden,
                message: "MiniMax 拒绝该请求（403），请稍后重试".to_string(),
            });
        }
        _ => {}
    }
    let response = sse::ensure_success(response, "MiniMax").await?;

    let mut state = StreamState::default();
    sse::read_sse_with(response, SseLimits::default(), false, false, |event| {
        handle_data(&mut state, event.data.trim(), &on_text, &on_reasoning)
    })
    .await?;

    let end = end_state(&state);
    Ok(WebReply {
        text: state.text,
        reasoning: state.reasoning,
        usage: None,
        end,
        vendor_stop: state.vendor_stop,
        error: state.error,
        vendor_code: None,
    })
}

/// 聊天 body 的 model 对象（纯函数便于测试）。官网抓包（2026-12-05，
/// agent.minimax.cn 会话内真实发送）：provider_id/model_id/reasoning/
/// thinking.effort/context_limit 五键，**无 variant**（文档 §6 的 variant 是
/// 打包分析推定，实测不发）。
///
/// 思考档三分（2026-12-05 真机目录实测）：显式关闭 → reasoning:false；
/// 有档位目录 → reasoning:true + effort 透传；无档位目录（如 M3
/// switchable 且未列 effort_options）→ **省略 reasoning**，服务端按模型
/// 默认（M3 默认开思考）。旧逻辑 levels 为空时发 reasoning:false，会把
/// M3 的思考强制关掉。
fn model_object(
    vendor_model: &str,
    context_length: usize,
    thinking_levels: &[String],
    effort: Option<&str>,
) -> Value {
    let mut model = json!({
        "provider_id": "minimax",
        "model_id": vendor_model,
        "context_limit": context_length,
    });
    if matches!(effort, Some("off") | Some("none")) {
        model["reasoning"] = json!(false);
    } else if !thinking_levels.is_empty() {
        model["reasoning"] = json!(true);
        if let Some(effort) = effort {
            model["thinking"] = json!({"effort": effort});
        }
    }
    model
}

/// 单帧归约：`[DONE]` 只是传输分隔符，业务完成必须 chunk/message 的 finish 标记。
fn handle_data(
    state: &mut StreamState,
    data: &str,
    on_text: &OnText,
    on_reasoning: &OnReasoning,
) -> Result<Control> {
    if data.is_empty() {
        return Ok(Control::Continue);
    }
    if data == "[DONE]" {
        return Ok(Control::Stop);
    }
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        state.business_error = true;
        state.error.get_or_insert(WebErrorKind::ProtocolAborted);
        return Ok(Control::Continue);
    };
    state.apply(&value, on_text, on_reasoning);
    Ok(Control::Continue)
}

fn end_state(state: &StreamState) -> StreamEnd {
    if state.business_error {
        StreamEnd::BusinessError
    } else if state.done {
        StreamEnd::Completed
    } else {
        StreamEnd::TransportClosed
    }
}

#[derive(Debug, Default)]
struct StreamState {
    text: String,
    reasoning: Option<String>,
    done: bool,
    business_error: bool,
    error: Option<WebErrorKind>,
    vendor_stop: Option<String>,
    /// 是否收到过 type=6 增量；type=2 只在没有增量时兜底。
    saw_chunk: bool,
}

impl StreamState {
    fn apply(&mut self, value: &Value, on_text: &OnText, on_reasoning: &OnReasoning) {
        // 截断优先于成功终止（§15.6）：任何厂商的 length/max_tokens 停止都不落库。
        if self.vendor_stop.is_none() && util::length_stop(value) {
            self.vendor_stop = Some("length".to_string());
        }
        if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
            self.business_error = true;
            let message = error.get("message").and_then(Value::as_str).unwrap_or("");
            self.error = Some(util::classify_code(message).unwrap_or(WebErrorKind::Forbidden));
            return;
        }
        let kind = value.get("type").and_then(Value::as_i64).unwrap_or(0);
        match kind {
            6 => {
                let Some(chunk) = value.get("agent_message_chunk") else {
                    return;
                };
                // stop/finish 标记可能嵌在 chunk 里，通用解析看不到（§15.6）。
                if self.vendor_stop.is_none() && util::length_stop(chunk) {
                    self.vendor_stop = Some("length".to_string());
                }
                if chunk.get("role").and_then(Value::as_str) == Some("user") {
                    return; // 回声帧
                }
                self.saw_chunk = true;
                if let Some(text) = chunk.get("thinking_content").and_then(Value::as_str) {
                    if !text.is_empty() {
                        self.reasoning
                            .get_or_insert_with(String::new)
                            .push_str(text);
                        on_reasoning(text);
                    }
                }
                if let Some(text) = chunk.get("msg_content").and_then(Value::as_str) {
                    if !text.is_empty() {
                        self.text.push_str(text);
                        on_text(text);
                    }
                }
                if chunk
                    .get("finish")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    self.done = true;
                }
            }
            2 => {
                let Some(message) = value.get("agent_message") else {
                    return;
                };
                // 停止原因先归约（即使收过增量帧，聚合帧里的截断也必须记录）。
                if self.vendor_stop.is_none() && util::length_stop(message) {
                    self.vendor_stop = Some("length".to_string());
                }
                if self.saw_chunk {
                    return;
                }
                let role = message.get("role").and_then(Value::as_str).unwrap_or("");
                if role == "user" {
                    return;
                }
                if let Some(text) = message.get("thinking_content").and_then(Value::as_str) {
                    if !text.is_empty() {
                        self.reasoning
                            .get_or_insert_with(String::new)
                            .push_str(text);
                        on_reasoning(text);
                    }
                }
                if let Some(text) = message.get("msg_content").and_then(Value::as_str) {
                    if !text.is_empty() {
                        self.text.push_str(text);
                        on_text(text);
                    }
                }
                // 成功只由合法 chunk 的 finish 标记驱动；聚合帧只参与错误/截断归约。
            }
            10 => {}
            _ => {
                let status = value
                    .get("status")
                    .or_else(|| value.get("statusInfo").and_then(|info| info.get("code")))
                    .and_then(Value::as_i64);
                if status == Some(3) {
                    self.business_error = true;
                    self.error.get_or_insert(WebErrorKind::Forbidden);
                }
            }
        }
    }
}

struct Fingerprint {
    wire: Vec<(String, String)>,
    signed: Vec<(String, String)>,
    unix_ms: i64,
}

fn fingerprint(token: &str, real_user_id: &str, region: &str) -> Fingerprint {
    let unix_ms = {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        (now.as_millis() / 1000 * 1000) as i64
    };
    let device_id: String = if real_user_id == "0" {
        "0".to_string()
    } else {
        // 官网语义（2026-12-05 实测）：query 里的 device_id 是 8 位**纯数字**
        // （页面每标签页随机生成，sessionStorage tab_device_id），服务器只验
        // 格式不绑定值——随机 8 位纯数字 200，`17`+17 位 hex（字母数字混排）
        // 被 message 端点拒 401（identity 端点不验，所以登录校验一直过）。
        // 这里按账号派生一个稳定的 8 位数字（同一账号同一"设备"）。
        let digest = util::md5_hex(real_user_id.as_bytes());
        let value = u32::from_be_bytes([
            u8::from_str_radix(&digest[0..2], 16).unwrap_or(0),
            u8::from_str_radix(&digest[2..4], 16).unwrap_or(0),
            u8::from_str_radix(&digest[4..6], 16).unwrap_or(0),
            u8::from_str_radix(&digest[6..8], 16).unwrap_or(0),
        ]);
        format!("{}", 10_000_000 + (value % 90_000_000))
    };
    // 顺序即协议（yy 依赖顺序，不能排序）。
    let ordered: Vec<(&str, Option<String>, Option<String>)> = vec![
        ("device_platform", Some("web".into()), Some("web".into())),
        ("biz_id", Some("3".into()), Some("3".into())),
        ("app_id", Some("3001".into()), Some("3001".into())),
        ("version_code", Some("22201".into()), Some("22201".into())),
        ("unix", Some(unix_ms.to_string()), Some(unix_ms.to_string())),
        (
            "timezone_offset",
            Some("28800".into()),
            Some("28800".into()),
        ),
        ("sys_language", Some("en".into()), Some("en".into())),
        ("lang", Some("en".into()), Some("en".into())),
        // wire 省略 → signed 用字面量 null
        ("uuid", None, Some("null".into())),
        ("device_id", Some(device_id.clone()), Some(device_id)),
        ("os_name", Some("Windows".into()), Some("Windows".into())),
        ("browser_name", Some("Chrome".into()), Some("Chrome".into())),
        ("device_memory", Some("16".into()), Some("16".into())),
        ("cpu_core_num", Some("8".into()), Some("8".into())),
        (
            "browser_language",
            Some("zh-CN".into()),
            Some("zh-CN".into()),
        ),
        (
            "browser_platform",
            Some("Win32".into()),
            Some("Win32".into()),
        ),
        (
            "user_id",
            Some(real_user_id.to_string()),
            Some(real_user_id.to_string()),
        ),
        ("op_ticket", None, Some("undefined".into())),
        ("screen_width", Some("1920".into()), Some("1920".into())),
        ("screen_height", Some("1080".into()), Some("1080".into())),
        (
            "token",
            if token.is_empty() {
                None
            } else {
                Some(token.to_string())
            },
            Some(if token.is_empty() {
                "null".to_string()
            } else {
                token.to_string()
            }),
        ),
        ("client", Some("web".into()), Some("web".into())),
        ("region", Some(region.into()), Some(region.into())),
    ];
    let mut wire = Vec::new();
    let mut signed = Vec::new();
    for (key, wire_value, signed_value) in ordered {
        if let Some(value) = wire_value {
            wire.push((key.to_string(), value));
        }
        if let Some(value) = signed_value {
            signed.push((key.to_string(), value));
        }
    }
    Fingerprint {
        wire,
        signed,
        unix_ms,
    }
}

#[allow(clippy::too_many_arguments)]
async fn signed_request(
    provider: &WebProvider,
    token: &str,
    real_user_id: &str,
    method: reqwest::Method,
    target: RequestHost,
    path: &str,
    body: Option<&Value>,
    stream: bool,
) -> Result<reqwest::Response> {
    provider.check_active()?;
    let endpoints = endpoints(provider.credential())?;
    let api = endpoints.api;
    let host = match target {
        RequestHost::Api => api,
        RequestHost::Stream => endpoints.stream,
    };
    let print = fingerprint(token, real_user_id, endpoints.region);
    let wire_query = util::query_string(&print.wire);
    let signed_query = util::query_string(&print.signed);
    let body_string = body.map(|value| value.to_string()).unwrap_or_default();
    let ts_s = print.unix_ms / 1000;
    let x_signature = util::md5_hex(format!("{ts_s}{SALT}{body_string}").as_bytes());
    let signed_target = format!("{path}?{signed_query}");
    let yy_body = if method == reqwest::Method::POST && !body_string.is_empty() {
        body_string.clone()
    } else {
        "{}".to_string()
    };
    let yy = util::md5_hex(
        format!(
            "{}_{}{}ooui",
            util::encode_uri_component(&signed_target),
            yy_body,
            util::md5_hex(print.unix_ms.to_string().as_bytes())
        )
        .as_bytes(),
    );

    let mut request = provider
        .client()
        .request(method, format!("{host}{path}?{wire_query}"))
        .headers(util::header_map(&[
            (
                "accept",
                if stream {
                    "text/event-stream, application/json, */*"
                } else {
                    "application/json, */*"
                },
            ),
            ("accept-language", "zh-CN"),
            ("content-type", "application/json"),
            ("origin", api),
            ("referer", &format!("{api}/")),
            ("user-agent", UA),
            ("token", token),
            ("x-timestamp", &ts_s.to_string()),
            ("x-signature", &x_signature),
            ("yy", &yy),
        ]));
    if let Some(body) = body {
        request = request.json(body);
    }
    request.send_with_cancel(provider.cancel_ref()).await
}

async fn discover_agent(provider: &WebProvider, token: &str, real_user_id: &str) -> Result<String> {
    provider.check_active()?;
    // `/config` 顺带创建 agent 记录（协议要求）。
    let _ = signed_request(
        provider,
        token,
        real_user_id,
        reqwest::Method::GET,
        RequestHost::Api,
        "/minimax-cloud/api/v1/config",
        None,
        false,
    )
    .await?;

    let response = signed_request(
        provider,
        token,
        real_user_id,
        reqwest::Method::GET,
        RequestHost::Api,
        "/minimax-cloud/api/v1/agent",
        None,
        false,
    )
    .await?;
    let value = util::read_json(response, "MiniMax", 256 * 1024).await?;
    let agents = value
        .get("agents")
        .and_then(Value::as_array)
        .or_else(|| value.get("data").and_then(Value::as_array))
        .ok_or_else(|| LlmError::BadResponse("MiniMax agent 列表缺失".to_string()))?;
    let pick = |role: &str| {
        agents.iter().find_map(|agent| {
            let agent_role = agent.get("agent_role").and_then(Value::as_str)?;
            if agent_role != role {
                return None;
            }
            let id = agent
                .get("name")
                .or_else(|| agent.get("id"))
                .and_then(|id| match id {
                    Value::String(text) => Some(text.clone()),
                    Value::Number(number) => Some(number.to_string()),
                    _ => None,
                })?;
            Some(id)
        })
    };
    for role in ["mavis", "general", "chat"] {
        if let Some(id) = pick(role) {
            return Ok(id);
        }
    }
    // 兜底：任何带 id 的 agent。
    agents
        .iter()
        .find_map(|agent| {
            agent
                .get("name")
                .or_else(|| agent.get("id"))
                .and_then(|id| match id {
                    Value::String(text) => Some(text.clone()),
                    Value::Number(number) => Some(number.to_string()),
                    _ => None,
                })
        })
        .ok_or_else(|| LlmError::Web {
            kind: WebErrorKind::Forbidden,
            message: "MiniMax 账号没有可用 agent".to_string(),
        })
}

async fn create_session(
    provider: &WebProvider,
    token: &str,
    real_user_id: &str,
    agent_id: &str,
) -> Result<String> {
    provider.check_active()?;
    let path = format!("/minimax-cloud/api/v1/agent/{agent_id}/session");
    let response = signed_request(
        provider,
        token,
        real_user_id,
        reqwest::Method::POST,
        // 2026-12-05 真机定案：建会话与其它 REST 一样在 **API host**——打
        // stream host 得 nginx 404（agent-stream 域不挂该路径），真机发送
        // 「HTTP 404」即此。只有 message 端点走 stream host（协议 §2.1/§5.4，
        // 双 host 对照实测：API host 200 + session_id，stream host 404）。
        RequestHost::Api,
        &path,
        // 协议 body：`{"agent_id","worktreeMode"}`（旧实现发 `{}`）。
        Some(&json!({"agent_id": agent_id, "worktreeMode": false})),
        false,
    )
    .await?;
    let value = util::read_json(response, "MiniMax", 128 * 1024).await?;
    let session = value
        .get("session_id")
        .or_else(|| value.get("sessionId"))
        .or_else(|| value.get("id"))
        .or_else(|| {
            value
                .get("data")
                .and_then(|data| data.get("session_id").or_else(|| data.get("id")))
        })
        .and_then(|id| id.as_str())
        .ok_or_else(|| LlmError::BadResponse("MiniMax 未返回 session_id".to_string()))?;
    // §19.2：路径参数必须是合法单路径段（不得含 / ? # 等）。
    if !is_single_path_segment(session) {
        return Err(LlmError::BadResponse(
            "MiniMax 返回的 session_id 不是合法路径段".to_string(),
        ));
    }
    Ok(session.to_string())
}

/// 单路径段：`[A-Za-z0-9_-]+`（vendor 返回的 id 进入 URL 路径前必须校验）。
fn is_single_path_segment(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

pub async fn refresh(_credential: &WebCredential) -> Result<WebCredential> {
    Err(LlmError::Web {
        kind: WebErrorKind::AuthExpired,
        message: "MiniMax 没有刷新接口，请重新登录".to_string(),
    })
}

pub async fn catalog(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Vec<WebModel>> {
    // r12-P2：目录端点同样不吃 "0" 哨兵——缺有效 ID 的存量凭据在发网前失败，
    // 刷新报错即保留已有目录/内置清单，等重登补齐。
    let real_user_id = chat_real_user_id(credential)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = signed_get(
        &client,
        credential,
        real_user_id,
        "/minimax-cloud/api/v1/config",
    )?
    .send_with_cancel(cancel)
    .await?;
    // HTTP 状态门在前（r2 评审）：先非 2xx 走统一状态分类，再严格有界读取
    // 正文——read_json 的截断式读取在「读到完整 JSON 后传输错误/超限」时
    // 会把前半截当完整响应发布成 live 快照；目录必须完整读取才允许替换旧
    // 快照。顺序不能反：非 2xx 的合法 JSON 体绝不能进入发布流程。
    if !response.status().is_success() {
        return Err(sse::error_status(response, "MiniMax").await);
    }
    let body = sse::read_body_strict(response, "MiniMax", 1024 * 1024).await?;
    let value = serde_json::from_str::<Value>(&body)
        .map_err(|_| LlmError::BadResponse("MiniMax 模型列表响应不可解析".to_string()))?;
    parse_config_catalog(&value)
}

/// /config 响应 → 目录（纯函数便于测试）。
///
/// 2026-12-05 真机实测（国内站重放）：/config 顶层键为
/// `models/beta/onboarding/ask_user_policy/base_resp`，`models` 是**顶层数组**
/// （条目含 model_id/display_name/context_limit/effort_options/
/// thinking_config/context_window_options，无 modalities）。旧解析读的
/// `providers[].config.models` 是 mcode 端点的形状（协议 §12.3），web
/// /config 上不存在 → 永远「模型列表为空」→ 选择器永远「模型列表未刷新」（2026-12-05 徽标文案已从「目录未刷新」改名）。
///
/// 条目严格校验（元宝轮同一原则）：缺 model_id / context_limit 缺失或不大
/// 于本地输出预算（8192）的条目让**整次拉取失败**保留旧快照——跳过坏行
/// 再发布会拿半份目录覆盖可用旧目录。档位忠实发布 effort_options（去重；
/// `default` 不发布＝未选择的既有语义；forced_on 模型服务端不接受关闭、
/// 不发布 `off`，2026-12-05 实测 M4/M3.1-Flash 均 forced_on）。
fn parse_config_catalog(value: &Value) -> Result<Vec<WebModel>> {
    // 窗口下限按运行时预算公式倒推（r1 评审 P2-1）：max_input =
    // context_length - max_tokens(8192) - 预留(512)，低于 8705 的条目发布
    // 后输入预算为零/为负，视为异常条目。
    const MIN_CONTEXT: usize = 8_192 + 512 + 1;
    // 业务码门（r1 评审 P2-1）：两处已知信封字段**都**检查（不互斥遮蔽）；
    // 显式非零/非 "0" 字符串/未知类型一律失败（fail-closed），null 视为未填。
    for path in ["/base_resp/status_code", "/statusInfo/code"] {
        let Some(code) = value.pointer(path) else {
            continue;
        };
        if code.is_null() {
            continue;
        }
        let code_value = code.as_i64().or_else(|| {
            code.as_str()
                .and_then(|text| text.trim().parse::<i64>().ok())
        });
        match code_value {
            Some(0) => {}
            Some(_) => {
                return Err(LlmError::BadResponse(
                    "MiniMax 模型列表接口返回业务错误".to_string(),
                ));
            }
            None => {
                return Err(LlmError::BadResponse(
                    "MiniMax 模型列表接口业务码类型异常".to_string(),
                ));
            }
        }
    }
    let models = value
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| LlmError::BadResponse("MiniMax 模型列表缺少 models 数组".to_string()))?;
    let mut out = Vec::new();
    for meta in models {
        let id = meta
            .get("model_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                LlmError::BadResponse("MiniMax 模型列表条目缺少 model_id".to_string())
            })?;
        let context_limit = meta
            .get("context_limit")
            .and_then(Value::as_u64)
            .and_then(|limit| usize::try_from(limit).ok())
            .filter(|limit| *limit >= MIN_CONTEXT)
            .ok_or_else(|| {
                LlmError::BadResponse(format!("MiniMax 模型 {id} 的 context_limit 异常"))
            })?;
        let label = meta
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or(id);
        // 响应无 modalities 字段且附件通道首版未开放（chat 侧一律拒绝）：
        // 不发布未经证实的能力。
        let forced_on = meta
            .pointer("/thinking_config/mode")
            .and_then(Value::as_str)
            == Some("forced_on");
        let mut efforts: Vec<String> = Vec::new();
        for value in meta
            .get("effort_options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            // `default` 不发布＝未选择的既有语义；forced_on 不发布 `off`。
            let Some(level) = value.as_str().filter(|value| {
                matches!(*value, "off" | "low" | "medium" | "high" | "xhigh" | "max")
            }) else {
                continue;
            };
            if forced_on && level == "off" {
                continue;
            }
            if !efforts.iter().any(|published| published == level) {
                efforts.push(level.to_string());
            }
        }
        out.push(WebModel {
            vendor_model: id.to_string(),
            canonical: canonical_id(WebVendor::Minimax, id),
            label: format!("MiniMax · {label}"),
            vision: false,
            files: false,
            thinking_levels: efforts,
            default_thinking: None,
            web_search: false,
            // 官网聊天请求体直发条目声明的 context_limit（M4=400000、
            // M3.1-Flash=512000，2026-12-05 实测）；聊天 body 直接用本值。
            context_length: context_limit,
            max_tokens: 8_192,
        });
    }
    // 同 id 跨条目重复按首现保留（MiMo 轮教训：不能假设目录条目唯一）。
    {
        let mut seen = std::collections::BTreeSet::new();
        out.retain(|model| seen.insert(model.vendor_model.clone()));
    }
    if out.is_empty() {
        return Err(LlmError::BadResponse("MiniMax 模型列表为空".to_string()));
    }
    Ok(out)
}

/// 身份响应里的游客标记层：根/身份层 + 两个账号对象（`userInfo` 驼峰为 CN 站
/// 实锤形状，`userinfo` 兼容旧记录；2026-12-05 重放实锤，旧注释的小写笔误已纠）。
fn guest_layers(identity: &Value) -> Vec<(&'static str, &Value)> {
    let mut layers = vec![("identity", identity)];
    for key in ["userInfo", "userinfo"] {
        if let Some(info) = identity
            .get(key)
            .filter(|info| info.as_object().is_some_and(|map| !map.is_empty()))
        {
            layers.push(("userinfo", info));
        }
    }
    layers
}

/// 服务端账号证据（r2 P0-03 / r3 P0 / r1-P1、r2-P2 评审收紧）：身份接口 200 +
/// 非业务错误之外，还要有**正面**账号字段——顶层 realUserID / id 类键（值须
/// 形态合法），或账号对象内的**有效值**账号字段。**游客标记优先于一切账号
/// 字段**：根层与账号对象任一显式 `isGuest:true` 即判负；矛盾（Err）也判负。
/// 空对象、只有标记的对象（`{"isGuest":false}`）、只有无效值键（`realUserID:
/// "0"` / `nickname:null`，r2-P2）都不算证据——判定不了的形状 fail-closed。
fn account_evidence(identity: &Value) -> bool {
    match super::merge_guest_flags(&guest_layers(identity)) {
        // 任一层显式游客（含嵌套对象内，r1-P1）→ 不是已登录。
        Ok(Some(true)) => return false,
        // 层间矛盾（一处 true 一处 false）判定不了 → fail-closed。
        Err(_) => return false,
        _ => {}
    }
    if verified_real_user_id(identity).is_some() || super::has_account_identity(identity) {
        return true;
    }
    // 嵌套账号对象须有**有效值**的账号字段（r2-P2：键名存在不等于证据）。
    ["userInfo", "userinfo"].iter().any(|key| {
        identity
            .get(*key)
            .filter(|info| info.as_object().is_some_and(|map| !map.is_empty()))
            .is_some_and(|info| {
                super::has_account_identity(info)
                    || real_user_id_value(info.get("realUserID")).is_some()
            })
    })
}

pub async fn verify(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<bool> {
    // 登录有效性必须由同站身份接口给出正面证据（P0-03）：200 + 非业务错误
    // + 非游客由 fetch_identity/checked_identity 把关，这里只认证据键；
    // 凭据里的 real_user_id 单独不构成登录有效的证据。
    let Some(identity) = fetch_identity(credential, cancel).await? else {
        return Ok(false);
    };
    // 显式游客已在 checked_identity 单次合并判定（None → 未登录，可清除）；
    // 矛盾/类型错误也已在其内部上抛。这里只认正面账号证据（r3-P2）。
    // 候选 ID 互相矛盾与登录门同判（r4-P2）：BadResponse 保留凭据、只记本次
    // 核实失败，绝不能因为第一处有效就当已登录。
    if real_user_id_conflict(&identity) {
        return Err(LlmError::BadResponse(
            "MiniMax 身份响应的两处 realUserID 互相矛盾".to_string(),
        ));
    }
    if account_evidence(&identity) {
        return Ok(true);
    }
    Err(LlmError::BadResponse(
        "MiniMax 身份校验响应缺少账号信息".to_string(),
    ))
}

pub(super) async fn verify_for_login(
    credential: &mut WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<bool> {
    // 登录页 localStorage（user_detail_agent）带出的 realUserID 只是候选
    // 字段（P0-03）：登录有效性必须由同站身份接口的 200 + 非游客 + 账号
    // 证据背书。CN 站账号信息在 data.userInfo（驼峰，2026-12-05 重放实锤），
    // 服务端 realUserID 优先入库；页面带出的 ID 在服务端证据成立时补位。
    let stored = credential
        .fields
        .get("real_user_id")
        .filter(|id| super::valid_real_user_id(id))
        .cloned();
    let identity = match fetch_identity(credential, cancel).await {
        Ok(Some(identity)) => identity,
        // 401/游客：页面材料可能尚未写完（token 刚写入、账号信息未落），
        // 按未就绪继续有界轮询（P1-06：Err 会让安卓侧把登录窗直接关掉）。
        Ok(None) => return Ok(false),
        // 瞬时请求失败（HTTP/网络层）：同样按未就绪重试。
        Err(LlmError::BadStatus { .. })
        | Err(LlmError::Transport { .. })
        | Err(LlmError::Http(_)) => return Ok(false),
        // 业务错误/结构异常（永久性）：交上层提示，不再空转。
        Err(error) => return Err(error),
    };
    // 账号证据（含嵌套对象内的游客标记，r1-P1）先行：游客/无证据一律未就绪，
    // 绝不能因为找到嵌套 realUserID 就跳过游客判定直接入库。
    // 两处 realUserID（CN 驼峰与国际站顶层）同时有效且指向不同账号 → 结构
    // 异常（r2-P2）：拒绝入库并交上层提示，不猜哪个可信。
    if real_user_id_conflict(&identity) {
        return Err(LlmError::BadResponse(
            "MiniMax 身份响应的两处 realUserID 互相矛盾".to_string(),
        ));
    }
    if !account_evidence(&identity) {
        return Ok(false);
    }
    if publish_real_user_id(credential, stored.as_deref(), &identity) {
        return Ok(true);
    }
    Ok(false)
}

/// 身份证据成立后的 ID 入库判定（r13-P1 抽出）：服务端 realUserID 优先；
/// 页面候选回退必须过**发送判据**（sendable_real_user_id，u64 可解析）——
/// 入库即发布为「可发送」的登录态，20 位超 u64 的候选从这条路入库只会造出
/// 「登录成功却无法发送」的凭据。返回是否已就绪（true = 带上了可发送 ID）。
fn publish_real_user_id(
    credential: &mut WebCredential,
    stored: Option<&str>,
    identity: &Value,
) -> bool {
    if let Some(real_user_id) = verified_real_user_id(identity) {
        credential
            .fields
            .insert("real_user_id".to_string(), real_user_id);
        return true;
    }
    match stored {
        Some(real_user_id) if sendable_real_user_id(real_user_id) => {
            credential
                .fields
                .insert("real_user_id".to_string(), real_user_id.to_string());
            true
        }
        // CN 已确认账号但页面 ID 尚未写入/不可发送（超 u64 等）：not ready，
        // 等下一轮材料。
        _ => false,
    }
}

fn real_user_id_value(node: Option<&Value>) -> Option<String> {
    match node? {
        Value::String(value)
            if value.parse::<u64>().ok().is_some_and(|id| id > 0)
                && value.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            Some(value.clone())
        }
        Value::Number(value) => value.as_u64().filter(|id| *id > 0).map(|id| id.to_string()),
        _ => None,
    }
}

/// 两处服务端 realUserID 是否同时有效且互不相同（r2-P2）。
/// 服务端 realUserID 的已知位置（r3-P2 共用一份）：CN 驼峰对象、旧小写对象、
/// 国际站顶层。证据、冲突检查与入库读取都必须走同一份列表，避免「证据认了
/// 小写对象、保存却回退页面缓存」的错位。
fn real_user_id_candidates(identity: &Value) -> Vec<Option<&Value>> {
    vec![
        identity
            .get("userInfo")
            .and_then(|info| info.get("realUserID")),
        identity
            .get("userinfo")
            .and_then(|info| info.get("realUserID")),
        identity.get("realUserID"),
    ]
}

fn real_user_id_conflict(identity: &Value) -> bool {
    let values: Vec<String> = real_user_id_candidates(identity)
        .into_iter()
        .filter_map(real_user_id_value)
        .collect();
    values
        .iter()
        .any(|value| values.iter().any(|other| other != value))
}

fn verified_real_user_id(identity: &Value) -> Option<String> {
    // CN 站 realUserID 在 data.userInfo（驼峰，2026-12-05 重放实锤）；
    // 协议文档的顶层形状适用于国际站。同时有效且冲突由
    // real_user_id_conflict 在入库前拦截，这里按位置优先级返回第一个。
    real_user_id_candidates(identity)
        .into_iter()
        .filter_map(real_user_id_value)
        .next()
}

async fn fetch_identity(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Option<Value>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    // 身份端点支持在尚未取得 realUserID 时进行同站请求。
    let response = signed_get(&client, credential, "0", "/v1/api/user/info")?
        .send_with_cancel(cancel)
        .await?;
    let status = response.status();
    if status.as_u16() == 401 {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(LlmError::BadStatus {
            status: status.as_u16(),
            body: "upstream_error".to_string(),
        });
    }
    let body = sse::read_body_strict(response, "MiniMax", 64 * 1024).await?;
    let value = serde_json::from_str::<Value>(&body)
        .map_err(|_| LlmError::BadResponse("MiniMax 身份校验响应不可解析".to_string()))?;
    checked_identity(value)
}

fn checked_identity(mut value: Value) -> Result<Option<Value>> {
    let identity = value.get("data").unwrap_or(&value);
    if [&value, identity]
        .into_iter()
        .any(|profile| profile.get("error").is_some_and(|error| !error.is_null()))
        || ["/base_resp/status_code", "/statusInfo/code"]
            .into_iter()
            .filter_map(|path| value.pointer(path))
            .any(|code| code.as_i64() != Some(0) && code.as_str() != Some("0"))
    {
        return Err(LlmError::BadResponse(
            "MiniMax 身份接口返回业务错误".to_string(),
        ));
    }
    // 单次合并全部游客标记层（r3-P2）：根、data 与两个账号对象拼写——此前
    // checked/verify 分两次合并会丢失跨层矛盾（root:false + data.userInfo:true
    // 曾被并成「游客」清掉凭据；data:true 则提前返回、跳过嵌套 false/非法值）。
    // 一致的显式游客 → None（未登录，可清除）；类型错误/矛盾 → BadResponse。
    let mut layers: Vec<(&str, &Value)> = vec![("root", &value), ("identity", identity)];
    for key in ["userInfo", "userinfo"] {
        if let Some(info) = identity
            .get(key)
            .filter(|info| info.as_object().is_some_and(|map| !map.is_empty()))
        {
            layers.push(("userinfo", info));
        }
    }
    if super::merge_guest_flags(&layers)? == Some(true) {
        return Ok(None);
    }
    Ok(Some(
        value.get_mut("data").map(Value::take).unwrap_or(value),
    ))
}

fn signed_get(
    client: &reqwest::Client,
    credential: &WebCredential,
    real_user_id: &str,
    path: &str,
) -> Result<reqwest::RequestBuilder> {
    let endpoints = endpoints(credential)?;
    let api = endpoints.api;
    let token = credential.require("token", "token")?;
    let print = fingerprint(token, real_user_id, endpoints.region);
    let query = util::query_string(&print.wire);
    let signed_query = util::query_string(&print.signed);
    let ts_s = print.unix_ms / 1000;
    let x_signature = util::md5_hex(format!("{ts_s}{SALT}").as_bytes());
    let yy = util::md5_hex(
        format!(
            "{}_{}{}ooui",
            util::encode_uri_component(&format!("{path}?{signed_query}")),
            "{}",
            util::md5_hex(print.unix_ms.to_string().as_bytes())
        )
        .as_bytes(),
    );
    Ok(client
        .get(format!("{api}{path}?{query}"))
        .headers(util::header_map(&[
            ("accept", "application/json, */*"),
            ("content-type", "application/json"),
            ("origin", api),
            ("referer", &format!("{api}/")),
            ("user-agent", UA),
            ("token", token),
            ("x-timestamp", &ts_s.to_string()),
            ("x-signature", &x_signature),
            ("yy", &yy),
        ])))
}

#[allow(dead_code)]
fn unused(_: &[u8]) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn noops() -> (OnText, OnReasoning) {
        (Arc::new(|_: &str| {}), Arc::new(|_: &str| {}))
    }

    #[test]
    fn publish_real_user_id_gates_page_candidate_on_sendable() {
        // r13-P1 回归：登录回退发布点与发送侧同口径——20 位超 u64 的页面候选
        // 在发送侧永远 MaterialIncomplete，不得经回退入库成「登录成功」。
        let credential_with = |stored: Option<&str>| {
            let mut fields = std::collections::BTreeMap::new();
            fields.insert("token".to_string(), "t".to_string());
            if let Some(id) = stored {
                fields.insert("real_user_id".to_string(), id.to_string());
            }
            WebCredential::new(WebVendor::Minimax, fields)
        };
        // 无 realUserID 的身份证据（只有 id 字段）+ 20 位超 u64 页面候选 →
        // 不得发布（r13-P1 场景）。
        let mut credential = credential_with(Some("18446744073709551616"));
        let identity = json!({"userInfo": {"id": 42, "isGuest": false}});
        assert!(!publish_real_user_id(
            &mut credential,
            Some("18446744073709551616"),
            &identity
        ));
        assert_eq!(credential.get("real_user_id"), Some("18446744073709551616"));
        // 同形状 + 短 ID（可发送口径）→ 发布。
        let mut credential = credential_with(Some("123"));
        assert!(publish_real_user_id(
            &mut credential,
            Some("123"),
            &identity
        ));
        assert_eq!(credential.get("real_user_id"), Some("123"));
        // 服务端 realUserID 优先（不受候选影响）。
        let mut credential = credential_with(Some("123"));
        let server = json!({"userInfo": {"realUserID": "585231085353607177", "isGuest": false}});
        assert!(publish_real_user_id(&mut credential, Some("123"), &server));
        assert_eq!(credential.get("real_user_id"), Some("585231085353607177"));
        // 无候选无服务端 ID → 未就绪。
        let mut credential = credential_with(None);
        assert!(!publish_real_user_id(&mut credential, None, &identity));
    }

    #[test]
    fn chat_real_user_id_matches_identity_ingestion_criterion() {
        // r12-P1：登录入库（real_user_id_value：非零纯数字、可解析 u64）接受
        // 的 ID，聊天/目录发送必须同样接受——「短 ID 登录成功、发送被拒」的
        // 契约分裂会让同一次登录白发。
        let credential = |id: Option<&str>| {
            let mut fields = std::collections::BTreeMap::new();
            fields.insert("token".to_string(), "t".to_string());
            if let Some(id) = id {
                fields.insert("real_user_id".to_string(), id.to_string());
            }
            WebCredential::new(WebVendor::Minimax, fields)
        };
        // 短 ID（身份侧可入库）必须放行。
        assert!(chat_real_user_id(&credential(Some("123"))).is_ok());
        // 18 位 CN 实测形状放行。
        assert!(chat_real_user_id(&credential(Some("585231085353607177"))).is_ok());
        // 缺失 / "0" / 非数字 / 溢出 u64 一律 MaterialIncomplete。
        assert!(matches!(
            chat_real_user_id(&credential(None)),
            Err(LlmError::Web {
                kind: WebErrorKind::MaterialIncomplete,
                ..
            })
        ));
        for bad in ["0", "", "abc", "12a", "01234567890123456789012345"] {
            assert!(
                matches!(
                    chat_real_user_id(&credential(Some(bad))),
                    Err(LlmError::Web {
                        kind: WebErrorKind::MaterialIncomplete,
                        ..
                    })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn device_id_is_numeric_only_and_stable_per_account() {
        // 2026-12-05 真机 401 定案：message 端点只接受纯数字 device_id（官网
        // tab_device_id 语义）；`17`+hex 字母数字混排被拒 401，且 identity 端
        // 点不验该格式（登录校验一直过的原因）。回归：格式纯数字 + 按账号稳定。
        let device_id = |uid: &str| {
            fingerprint("tok", uid, "cn")
                .wire
                .into_iter()
                .find(|(key, _)| key == "device_id")
                .map(|(_, value)| value)
                .unwrap()
        };
        let a = device_id("585231085353607177");
        assert!(!a.is_empty() && a != "0");
        assert!(a.bytes().all(|byte| byte.is_ascii_digit()), "{a}");
        // r11-P2：直接钉死长度——官网 tab_device_id 语义（8 位），1 位或 19 位
        // 都进过 401。
        assert_eq!(a.len(), 8, "{a}");
        assert_eq!(a, device_id("585231085353607177"), "同账号应稳定");
        assert_ne!(a, device_id("585231085353607178"), "不同账号应不同");
        // 未取得 realUserID（登录校验路径）保持 "0"。
        assert_eq!(device_id("0"), "0");
    }

    #[test]
    fn account_evidence_rejects_empty_and_guest_shapes() {
        // r3 P0：空对象/空 userinfo/userinfo 内嵌游客标记都不构成账号证据；
        // 判定不了的形状 fail-closed。r1-P1：嵌套对象内的显式游客标记优先于
        // 一切账号字段；标记矛盾判负。
        for identity in [
            json!({}),
            json!({"data": {}}),
            json!({"userInfo": {}}),
            json!({"userInfo": {"isGuest": true}}),
            json!({"userinfo": {}}),
            json!({"userinfo": {"isGuest": true}}),
            json!({"id": 42, "isGuest": true}),
            // r1-P1 回归：嵌套 realUserID + 同对象显式游客 → 游客优先。
            json!({"userInfo": {"realUserID": "123456789012345678", "isGuest": true}}),
            // 只有标记的对象（显式非游客）没有实质资料，不算证据。
            json!({"userInfo": {"isGuest": false}}),
            json!({"userinfo": {"isGuest": false}}),
            // 嵌套对象只有 null 标记（类型未知）→ merge_guest_flags 报结构错误
            // → account_evidence 判负（fail-closed）。
            json!({"userinfo": {"isGuest": null, "nickname": "用户"}}),
            // 两种拼写同现且标记矛盾 → fail-closed。
            json!({
                "userInfo": {"realUserID": "123456789012345678", "isGuest": false},
                "userinfo": {"isGuest": true}
            }),
        ] {
            assert!(!account_evidence(&identity), "{identity}");
        }
        assert!(account_evidence(
            &json!({"realUserID": "123456789012345678"})
        ));
        // CN 站实锤形状（2026-12-05 重放）：账号在 data.userInfo（驼峰）。
        let cn = json!({
            "userInfo": {
                "userID": "PQnygdvjBZne",
                "realUserID": "585231085353607177",
                "name": "MiniMax336934",
                "phone": "13800000000"
            },
            "relation": 0
        });
        assert!(account_evidence(&cn));
        assert_eq!(
            verified_real_user_id(&cn).as_deref(),
            Some("585231085353607177")
        );
        // 同对象显式非游客标记 + 嵌套 realUserID：证据成立（r1-P1 正向）。
        assert!(account_evidence(&json!({
            "userInfo": {"realUserID": "123456789012345678", "isGuest": false}
        })));
        // r2-P2：键名存在不等于证据——值须形态合法（realUserID 无效值、
        // nickname 为 null 都判负）。
        assert!(!account_evidence(&json!({
            "userInfo": {"isGuest": false, "realUserID": "0"}
        })));
        assert!(!account_evidence(&json!({"userinfo": {"nickname": null}})));
        // r2-P2 语义收紧（值校验，fail-closed）：旧形状假设「nickname 即证据」
        // 作废——未被 has_account_identity 认可的键值不算账号字段。
        assert!(!account_evidence(
            &json!({"userinfo": {"nickname": "用户"}})
        ));
        assert!(!account_evidence(&json!({
            "userinfo": {"nickname": "用户", "guest": false}
        })));
        // 有效值账号字段仍然成立（has_account_identity 认 id 类/email/phone）。
        assert!(account_evidence(
            &json!({"userinfo": {"phone": "13800000000"}})
        ));
    }

    #[test]
    fn conflicting_real_user_ids_are_rejected() {
        // r2-P2：两处 realUserID 同时有效且不同 → 结构冲突。
        assert!(real_user_id_conflict(&json!({
            "userInfo": {"realUserID": "123456789012345678"},
            "realUserID": "923456789012345678"
        })));
        // 同值/单处/无效值都不算冲突。
        assert!(!real_user_id_conflict(&json!({
            "userInfo": {"realUserID": "123456789012345678"},
            "realUserID": "123456789012345678"
        })));
        assert!(!real_user_id_conflict(
            &json!({"userInfo": {"realUserID": "123456789012345678"}})
        ));
        assert!(!real_user_id_conflict(&json!({"realUserID": "0"})));
        // 冲突时 verified_real_user_id 返回第一处，入库由调用方的 conflict 门拦。
        assert_eq!(
            verified_real_user_id(&json!({
                "userInfo": {"realUserID": "123456789012345678"},
                "realUserID": "923456789012345678"
            }))
            .as_deref(),
            Some("123456789012345678")
        );
    }

    #[test]
    fn routes_minimax_requests_by_credential_origin() {
        let mut credential = WebCredential::new(WebVendor::Minimax, Default::default());
        let global = endpoints(&credential).unwrap();
        assert_eq!(global.api, super::super::super::MINIMAX_GLOBAL_ORIGIN);
        assert_eq!(global.stream, "https://agent-stream.minimax.io");
        assert_eq!(global.region, "en");

        credential
            .fields
            .insert("login_origin".into(), MINIMAX_CHINA_ORIGIN.into());
        let china = endpoints(&credential).unwrap();
        assert_eq!(china.api, MINIMAX_CHINA_ORIGIN);
        assert_eq!(china.stream, "https://agent-stream.minimax.cn");
        let print = fingerprint("test-token", "test-id", china.region);
        let china_region = ("region".to_string(), "cn".to_string());
        assert!(print.wire.contains(&china_region));
        assert!(print.signed.contains(&china_region));

        credential
            .fields
            .insert("login_origin".into(), "https://account.minimax.cn".into());
        assert!(endpoints(&credential).is_err());
    }

    #[test]
    fn preserves_large_account_ids_from_minimax_identity_response() {
        for identity in [
            json!({"realUserID": "123456789012345678"}),
            json!({"realUserID": 123456789012345678u64}),
        ] {
            assert_eq!(
                verified_real_user_id(&identity).as_deref(),
                Some("123456789012345678")
            );
        }
        assert!(verified_real_user_id(&json!({"userID": "unrelated"})).is_none());
    }

    #[test]
    fn minimax_identity_rejects_error_envelopes_with_an_account_id() {
        for error in [
            json!({"error":{"code":"unauthorized"},"data":{"realUserID":"123"}}),
            json!({"base_resp":{"status_code":1022100011},"data":{"realUserID":"123"}}),
            json!({"statusInfo":{"code":"1022100011"},"data":{"realUserID":"123"}}),
        ] {
            assert!(checked_identity(error).is_err());
        }
        let identity =
            checked_identity(json!({"statusInfo":{"code":0},"data":{"realUserID":"123"}}))
                .unwrap()
                .unwrap();
        assert_eq!(verified_real_user_id(&identity).as_deref(), Some("123"));
    }

    #[test]
    fn china_identity_request_uses_bootstrap_account_on_same_site() {
        let credential = WebCredential::new(
            WebVendor::Minimax,
            [
                ("login_origin".into(), MINIMAX_CHINA_ORIGIN.into()),
                ("token".into(), "test-token".into()),
            ]
            .into_iter()
            .collect(),
        );
        let request = signed_get(
            &reqwest::Client::new(),
            &credential,
            "0",
            "/v1/api/user/info",
        )
        .unwrap()
        .build()
        .unwrap();
        assert_eq!(request.url().host_str(), Some("agent.minimax.cn"));
        assert_eq!(request.url().path(), "/v1/api/user/info");
        assert!(request
            .url()
            .query_pairs()
            .any(|(k, v)| k == "user_id" && v == "0"));
        assert!(request
            .url()
            .query_pairs()
            .any(|(k, v)| k == "region" && v == "cn"));
        assert!(request.headers().contains_key("x-signature"));
    }

    #[test]
    fn done_marker_alone_is_transport_close() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        let control = handle_data(&mut state, "[DONE]", &on_text, &on_reasoning).unwrap();
        assert!(matches!(control, Control::Stop));
        assert_eq!(end_state(&state), StreamEnd::TransportClosed);
    }

    #[test]
    fn chunk_finish_completes() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"hi","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(end_state(&state), StreamEnd::Completed);
    }

    #[test]
    fn chunk_embedded_length_is_recorded() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(state.vendor_stop.as_deref(), Some("length"));
    }

    #[test]
    fn business_error_wins_over_done() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":9,"status":3}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(end_state(&state), StreamEnd::BusinessError);
    }

    #[test]
    fn model_object_reasoning_branches_match_catalog_capability() {
        // 2026-12-05 三分支（chat body）：显式关闭 → reasoning:false；
        // 有档位 → reasoning:true + effort 透传；无档位（M3 switchable）→
        // 省略 reasoning（服务端默认开），旧逻辑发 false 会关掉 M3 思考。
        let levels = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let off = model_object("M", 512_000, &levels(&["off", "high"]), Some("off"));
        assert_eq!(off["reasoning"], json!(false));
        assert!(off.get("thinking").is_none());

        let on = model_object("M", 512_000, &levels(&["low", "high"]), Some("high"));
        assert_eq!(on["reasoning"], json!(true));
        assert_eq!(on["thinking"], json!({"effort": "high"}));

        // 目录未声明档位且未显式关闭：不发 reasoning（M3 服务端默认开思考）。
        let server_default = model_object("MiniMax-M3", 400_000, &levels(&[]), None);
        assert!(server_default.get("reasoning").is_none());
        assert!(server_default.get("thinking").is_none());
        assert_eq!(server_default["context_limit"], json!(400_000));
    }

    #[test]
    fn catalog_parses_top_level_models_array_from_web_config() {
        // 2026-12-05 真机实测（国内站 /config 重放）：顶层键 models/beta/
        // onboarding/ask_user_policy/base_resp，models 是顶层数组——旧解析读
        // providers[].config.models（mcode 形状）→ 永远「目录为空」→ 选择器
        // 永远「模型列表未刷新」。形状逐字段对齐实测条目。
        let body = json!({
            "models": [
                {
                    "effort_options": ["default", "low", "medium", "high", "xhigh", "max"],
                    "default_effort": "default",
                    "provider_id": "minimax",
                    "display_name": "M4",
                    "context_limit": 400000,
                    "thinking_config": {"mode": "forced_on"},
                    "context_window_option_hints": {"1000000": "higher_usage"},
                    "model_id": "MiniMax-M4",
                    "supported_variants": ["", "thinking"],
                    "context_window_options": [400000, 1000000]
                },
                {
                    "supported_variants": ["", "thinking"],
                    "thinking_config": {"mode": "switchable", "default_value": "true"},
                    "provider_id": "minimax",
                    "model_id": "MiniMax-M3",
                    "display_name": "M3",
                    "context_limit": 400000
                }
            ],
            "beta": {"contextWindowUsage": true},
            "onboarding": {},
            "ask_user_policy": {},
            "base_resp": {"status_code": 0, "status_msg": ""}
        });
        let parsed = parse_config_catalog(&body).unwrap();
        assert_eq!(parsed.len(), 2);
        // M4：forced_on → 不发布 off；`default` 不发布（＝未选择语义）；
        // 其余档位忠实发布（含 xhigh，展示名「极高」与 max 可区分）。
        let m4 = &parsed[0];
        assert_eq!(m4.vendor_model, "MiniMax-M4");
        assert_eq!(m4.label, "MiniMax · M4");
        assert_eq!(
            m4.thinking_levels,
            ["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(m4.context_length, 400_000);
        // M3：无 effort_options → 空档位（不可调）。
        let m3 = &parsed[1];
        assert_eq!(m3.vendor_model, "MiniMax-M3");
        assert!(m3.thinking_levels.is_empty());
        assert_eq!(m3.context_length, 400_000);
        // 响应无 modalities 且附件通道未开放 → 能力不发布。
        assert!(!m4.vision);
        assert!(!m4.files);
    }

    #[test]
    fn catalog_fails_whole_pull_on_broken_entries() {
        // 条目严格校验：坏条目让整次拉取失败保留旧快照——跳过坏行发布会
        // 拿半份目录覆盖可用旧目录。
        for broken in [
            // 缺 model_id
            json!({"models": [{"display_name": "X", "context_limit": 400000}],
                   "base_resp": {"status_code": 0}}),
            // context_limit 缺失
            json!({"models": [{"model_id": "MiniMax-M4", "display_name": "M4"}],
                   "base_resp": {"status_code": 0}}),
            // context_limit 不大于本地输出预算（8192）
            json!({"models": [{"model_id": "MiniMax-M4", "context_limit": 8192}],
                   "base_resp": {"status_code": 0}}),
        ] {
            assert!(parse_config_catalog(&broken).is_err(), "{broken}");
        }
    }

    #[test]
    fn catalog_rejects_business_error_and_missing_models() {
        let model = |limit: i64| {
            json!({"models": [{"model_id": "MiniMax-M4", "display_name": "M4",
                               "context_limit": limit}],
                   "base_resp": {"status_code": 0}})
        };
        // base_resp.status_code 非 0 = 业务错误，不发布空列表冒充成功。
        let business_error = json!({"models": [{"model_id": "MiniMax-M4", "context_limit": 400000}],
                                    "base_resp": {"status_code": 1022100011}});
        assert!(parse_config_catalog(&business_error).is_err());
        // r1 评审 P2-1：两处信封字段**都**检查——base_resp=0 不能遮蔽
        // statusInfo=非 0；字符串数字按值判；未知类型 fail-closed；null 放行。
        let shadowed = json!({"models": [{"model_id": "MiniMax-M4", "context_limit": 400000}],
                              "base_resp": {"status_code": 0},
                              "statusInfo": {"code": 7}});
        assert!(
            parse_config_catalog(&shadowed).is_err(),
            "statusInfo=7 被放行"
        );
        let string_zero = json!({"models": [{"model_id": "MiniMax-M4", "context_limit": 400000}],
                                 "statusInfo": {"code": "0"}});
        assert!(parse_config_catalog(&string_zero).is_ok());
        let string_bad = json!({"models": [{"model_id": "MiniMax-M4", "context_limit": 400000}],
                                "statusInfo": {"code": "1022100011"}});
        assert!(parse_config_catalog(&string_bad).is_err());
        let type_bad = json!({"models": [{"model_id": "MiniMax-M4", "context_limit": 400000}],
                              "statusInfo": {"code": true}});
        assert!(
            parse_config_catalog(&type_bad).is_err(),
            "未知业务码类型应 fail-closed"
        );
        let null_code = json!({"models": [{"model_id": "MiniMax-M4", "context_limit": 400000}],
                               "base_resp": {"status_code": null}});
        assert!(parse_config_catalog(&null_code).is_ok());
        // 缺 models 数组：结构异常。
        assert!(parse_config_catalog(&json!({"beta": {}})).is_err());
        // models 空数组：列表为空。
        assert!(parse_config_catalog(&json!({"models": []})).is_err());
        // 窗口下限按运行时预算倒推（8192+512）：8704 会让输入预算归零 → 拒绝。
        assert!(parse_config_catalog(&model(8_704)).is_err());
        assert!(parse_config_catalog(&model(8_705)).is_ok());
    }

    #[test]
    fn catalog_dedupes_repeated_model_ids() {
        // 同 id 跨条目重复按首现保留（MiMo 轮教训）。
        let body = json!({
            "models": [
                {"model_id": "MiniMax-M4", "display_name": "M4", "context_limit": 400000},
                {"model_id": "MiniMax-M4", "display_name": "M4-dup", "context_limit": 400000}
            ],
            "base_resp": {"status_code": 0}
        });
        let parsed = parse_config_catalog(&body).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].label, "MiniMax · M4");
    }
}
