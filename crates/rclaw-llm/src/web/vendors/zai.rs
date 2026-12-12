//! Z.ai（chat.z.ai）适配器。
//!
//! 协议依据：`work_tmp/webproto/zai.md`（2026-11-30）。
//! - `Authorization: Bearer <token>` + `X-Signature`（HMAC-SHA256 双段）；
//! - 聊天 `POST /api/v2/chat/completions`，原生 `messages[]`（system 也走消息）；
//! - 免费模型要求 `captcha_verify_param`（阿里云 SceneId=didk33e0，TTL≈4min）：
//!   缺失时返回类型化 [`WebErrorKind::Captcha`]，由运行时挂起发送并打开验证窗口；
//! - SSE：`data: {type:"chat:completion", data:{phase,delta_content,edit_content,done}}`，
//!   `phase="done"` 结束。

use serde_json::{json, Value};

use super::util::SendWithCancel as _;
use crate::error::{LlmError, Result};
use crate::provider::{OnReasoning, OnText};

use super::super::projection::{WebMedia, WebPrompt};
use super::super::sse::{self, read_capped_body, Control, SseLimits};
use super::super::{
    catalog::canonical_id, zai_login_origin, StreamEnd, WebCredential, WebErrorKind, WebModel,
    WebProvider, WebReply, WebVendor, ZAI_CHINA_ORIGIN, ZAI_GLOBAL_ORIGIN,
};
use super::util;

const SIGN_SECRET: &str = "key-@@@@)))()((9))-xxxx&&&%%%%%";
const FE_VERSION: &str = "prod-fe-1.2.53";
/// 中国站（zchat.z.ai）当前前端版本；签名方案与国际站相同，仅版本与端点不同。
const FE_VERSION_CN: &str = "prod-fe-1.2.68";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Safari/537.36";

fn credential_origin(credential: &WebCredential) -> Result<&'static str> {
    let origin = credential
        .fields
        .get("login_origin")
        .map(String::as_str)
        .unwrap_or(ZAI_GLOBAL_ORIGIN);
    zai_login_origin(origin)
        .ok_or_else(|| LlmError::Config("Z.ai 凭据的登录站点不受支持，请重新登录".to_string()))
}

/// 聊天端点路径（含尾斜杠）。两端统一 `/api/v2/`：ChatPage 按 `completion_version`
/// 状态选 `bs={1:/api,2:/api/v2}`，中国站实测 curl `POST /api/chat/completions` →
/// 404（路由未注册）、`POST /api/v2/...` → 403（路由存在、仅缺鉴权），即中国站
/// 运行态 completion_version=2。此前缺尾斜杠曾把 URL 拼成 `/apichat/completions`
///（nginx 静态 fallback → 405 HTML）。
fn chat_api_path(china: bool) -> &'static str {
    let _ = china;
    "/api/v2/"
}

pub async fn chat(
    provider: &WebProvider,
    prompt: &WebPrompt,
    on_text: OnText,
    on_reasoning: OnReasoning,
) -> Result<WebReply> {
    provider.check_active()?;
    let credential = provider.credential();
    let base = credential_origin(credential)?;
    let china = base == ZAI_CHINA_ORIGIN;
    let token = credential.require("token", "token")?;
    let user_id = util::jwt_claim(token, "id").unwrap_or_default();
    let request_id = util::uuid_v4();
    let timestamp = now_millis();
    let message_id = util::uuid_v4();
    let mut chat_id = util::uuid_v4();

    // 附件：逐个上传，然后把最后一条 user 消息改写成 image_url + text。
    let mut files = Vec::new();
    let mut images = Vec::new();
    if !prompt.media.is_empty() {
        if !provider.model().vision {
            return Err(LlmError::Web {
                kind: WebErrorKind::Unavailable,
                message: format!("Z.ai 模型 {} 不支持图片", provider.model().vendor_model),
            });
        }
        for media in &prompt.media {
            let uploaded = upload_file(provider, base, token, media).await?;
            images.push(
                uploaded
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            );
            files.push(json!({
                "type": "image",
                "file": uploaded,
                "id": uploaded.get("id").cloned().unwrap_or(Value::Null),
                "url": format!("/api/v1/files/{}/content", uploaded.get("id").and_then(Value::as_str).unwrap_or("")),
                "name": uploaded.get("filename").cloned().unwrap_or(Value::Null),
                "status": "uploaded",
                "size": media.bytes.len(),
                "error": "",
                "itemId": util::uuid_v4(),
                "media": "image",
                "ref_user_msg_id": message_id,
            }));
        }
    }

    if china {
        // 官网流程：新会话先 `POST /api/v1/chats/new` 拿服务端 id 再发送
        // （真实浏览器轨迹 2026-12-04），否则对话不会出现在官网会话列表。
        // 放在本地上传全部通过之后、发送之前：附件不支持/上传失败时不留
        // 上游空会话（发送失败后的重试仍会新建一次——官网客户端同样如此）。
        chat_id = create_chat(provider, base, token).await?;
    }

    let mut messages = prompt.native_messages();
    if !images.is_empty() {
        // 把最后一条 user 的 content 改写为 content 数组。
        if let Some(last) = messages.last_mut() {
            let text = last
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut content = images
                .iter()
                .map(|id| json!({"type": "image_url", "image_url": {"url": id}}))
                .collect::<Vec<_>>();
            content.push(json!({"type": "text", "text": text}));
            last["content"] = json!(content);
        }
    }

    let thinking = !matches!(provider.effort(), Some("off") | Some("none"))
        && provider.model().thinking_levels.iter().any(|_| true);
    let mut features = json!({
        "image_generation": false,
        "web_search": provider.search(),
        "auto_web_search": false,
        "preview_mode": false,
        "flags": [],
        "vlm_tools_enable": !images.is_empty(),
        "vlm_web_search_enable": false,
        "vlm_website_mode": false,
        "enable_thinking": thinking,
    });
    if let Some(effort) = provider.effort() {
        if thinking && matches!(effort, "low" | "high" | "max") {
            features["reasoning_effort"] = json!(effort);
        }
    }

    let signature_prompt = prompt.question.clone();
    let signature = signature(&request_id, timestamp, &user_id, &signature_prompt);
    let query = util::query_string(&chat_query_pairs(
        china,
        timestamp,
        &request_id,
        &user_id,
        token,
        base,
        &chat_id,
    ));

    let mut body = json!({
        "stream": true,
        "model": provider.model().vendor_model,
        "messages": messages,
        "signature_prompt": signature_prompt,
        "params": {},
        "extra": {},
        "features": features,
        "chat_id": chat_id,
        "id": util::uuid_v4(),
        "current_user_message_id": message_id,
        "files": files,
    });
    if let Some(captcha) = provider.captcha_param() {
        body["captcha_verify_param"] = json!(captcha);
    }

    provider.check_active()?;

    let response = provider
        .client()
        .post(format!(
            "{base}{}chat/completions?{query}",
            chat_api_path(china)
        ))
        .headers(headers(
            credential,
            base,
            token,
            &signature,
            &chat_id,
            fe_version(china),
        )?)
        .json(&body)
        .send_with_cancel(provider.cancel_ref())
        .await?;
    if response.status().as_u16() == 401 {
        return Err(LlmError::Web {
            kind: WebErrorKind::AuthExpired,
            message: "Z.ai 登录已失效，请重新登录".to_string(),
        });
    }
    let response = sse::ensure_success(response, "Z.ai").await?;

    let mut state = StreamState {
        china,
        ..Default::default()
    };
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

/// 单帧归约：空帧跳过；`[DONE]` 只是传输分隔符；JSON 坏帧按协议失败。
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

/// 终止类别：业务失败 > 厂商完成帧 > 传输关闭（[DONE]/EOF 都不算成功）。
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
    /// 已推送的累计文本，用于 edit_content 增量。
    emitted_len: usize,
    /// 中国站标记：登录失效特判只在 CN + 业务码 403 + 已观测文案同时成立
    /// 时生效（其余形状交回 classify_code，避免误吞权限/风控错误）。
    china: bool,
}

impl StreamState {
    fn apply(&mut self, value: &Value, on_text: &OnText, on_reasoning: &OnReasoning) {
        // 截断优先于成功终止（§15.6）：任何厂商的 length/max_tokens 停止都不落库。
        if self.vendor_stop.is_none() && util::length_stop(value) {
            self.vendor_stop = Some("length".to_string());
        }
        let Some(data) = value.get("data") else {
            return;
        };
        let inner = data.get("data").unwrap_or(data);
        let error = data
            .get("error")
            .filter(|error| !error.is_null())
            .or_else(|| inner.get("error").filter(|error| !error.is_null()));
        if let Some(error) = error {
            self.business_error = true;
            let code = error
                .get("code")
                .map(|code| match code {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            let detail = error.get("detail").and_then(Value::as_str).unwrap_or("");
            // 中国站对失效 token 不返回 HTTP 401，而是 200 SSE 业务错误
            // code=403 detail=当前用户无法使用此模型（2026-12-04 官网轨迹 +
            // diff matrix 实证：同账号同形状有效 token 全 200，过期 token
            // 一律此文案）。特判收窄到 CN + 403 + 该文案三条件同时成立；
            // 同文案的其他错误码、国际站同文案、CN 其他 403 都走常规分类，
            // 避免把限流/权限/验证码错误误判成登录失效而触发续期重发。
            let kind = if self.china && code == "403" && detail.contains("无法使用此模型") {
                WebErrorKind::AuthExpired
            } else {
                util::classify_code(&format!("{code} {detail}"))
                    .unwrap_or(WebErrorKind::ProtocolAborted)
            };
            self.error = Some(kind);
            return;
        }
        let phase = inner
            .get("phase")
            .or_else(|| data.get("phase"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if inner
            .get("done")
            .or_else(|| data.get("done"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || phase == "done"
        {
            self.done = true;
            return;
        }
        let delta = inner
            .get("delta_content")
            .or_else(|| data.get("delta_content"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let edit = inner
            .get("edit_content")
            .or_else(|| data.get("edit_content"))
            .and_then(Value::as_str)
            .unwrap_or("");
        match phase {
            "thinking" | "reasoner" => {
                if !delta.is_empty() {
                    self.reasoning
                        .get_or_insert_with(String::new)
                        .push_str(delta);
                    on_reasoning(delta);
                }
            }
            "answer" => {
                if !delta.is_empty() {
                    self.text.push_str(delta);
                    self.emitted_len = self.text.len();
                    on_text(delta);
                } else if !edit.is_empty() {
                    // edit_content 是快照，可能含 `</details>` 分隔思考与回答。
                    let answer = edit.rsplit("</details>").next().unwrap_or(edit);
                    self.replace_snapshot(answer, on_text);
                }
            }
            _ => {
                // other/tool_call：edit_content 是累计全文。
                if !edit.is_empty() {
                    self.replace_snapshot(edit, on_text);
                }
            }
        }
    }

    fn replace_snapshot(&mut self, snapshot: &str, on_text: &OnText) {
        if let Some(suffix) = snapshot.get(self.emitted_len..) {
            if !suffix.is_empty() {
                on_text(suffix);
                self.emitted_len = snapshot.len();
            }
            self.text = snapshot.to_string();
        } else if !snapshot.is_empty() {
            // 服务端重写了内容：无法撤回已推送文本，只更新权威值。
            self.text = snapshot.to_string();
            self.emitted_len = snapshot.len();
        }
    }
}

fn signature(request_id: &str, timestamp: i64, user_id: &str, prompt: &str) -> String {
    use base64::Engine as _;
    let request_info = format!("requestId,{request_id},timestamp,{timestamp},user_id,{user_id}");
    let content = base64::engine::general_purpose::STANDARD.encode(prompt.as_bytes());
    let sign_data = format!("{request_info}|{content}|{timestamp}");
    let period = timestamp / 300_000;
    let first = util::hmac_sha256_hex(SIGN_SECRET.as_bytes(), period.to_string().as_bytes());
    util::hmac_sha256_hex(first.as_bytes(), sign_data.as_bytes())
}

fn fe_version(china: bool) -> &'static str {
    if china {
        FE_VERSION_CN
    } else {
        FE_VERSION
    }
}

/// 聊天查询串字段。国际站保持既有最小集；中国站按站点 QJ 载荷补全环境字段
/// （ob_deob.js：小对象 {timestamp,requestId,user_id} + 大对象环境键全部进 URLSearchParams）。
/// 环境值取静态桌面合理值（与请求头 UA/sec-ch 一致的 Windows Chrome 身份）。
fn chat_query_pairs(
    china: bool,
    timestamp: i64,
    request_id: &str,
    user_id: &str,
    token: &str,
    base: &str,
    chat_id: &str,
) -> Vec<(String, String)> {
    let mut pairs = vec![
        ("timestamp".to_string(), timestamp.to_string()),
        ("requestId".into(), request_id.to_string()),
        ("user_id".into(), user_id.to_string()),
        ("version".into(), "0.0.1".into()),
        ("platform".into(), "web".into()),
        ("token".into(), token.to_string()),
        ("user_agent".into(), UA.to_string()),
        (
            "language".into(),
            if china { "zh-CN" } else { "en-US" }.to_string(),
        ),
        ("timezone".into(), "Asia/Shanghai".into()),
        ("current_url".into(), format!("{base}/c/{chat_id}")),
        ("pathname".into(), format!("/c/{chat_id}")),
    ];
    if china {
        let host = base
            .trim_start_matches("https://")
            .trim_start_matches("http://");
        let now = now_millis();
        pairs.extend([
            ("languages".into(), "zh-CN".into()),
            ("cookie_enabled".into(), "true".into()),
            ("screen_width".into(), "1920".into()),
            ("screen_height".into(), "1080".into()),
            ("screen_resolution".into(), "1920x1080".into()),
            ("viewport_height".into(), "1080".into()),
            ("viewport_width".into(), "1920".into()),
            ("viewport_size".into(), "1920x1080".into()),
            ("color_depth".into(), "24".into()),
            ("pixel_ratio".into(), "1".into()),
            ("search".into(), String::new()),
            ("hash".into(), String::new()),
            ("host".into(), host.into()),
            ("hostname".into(), host.into()),
            ("protocol".into(), "https:".into()),
            ("referrer".into(), String::new()),
            ("title".into(), "新聊天".into()),
            ("timezone_offset".into(), "-480".into()),
            ("local_time".into(), iso8601_utc(now)),
            ("utc_time".into(), rfc1123_utc(now)),
            // ChatPage 第 6 实参：`urlParams + "&signature_timestamp=<发送时间戳>"`。
            ("signature_timestamp".into(), timestamp.to_string()),
            ("is_mobile".into(), "false".into()),
            ("is_touch".into(), "false".into()),
            ("max_touch_points".into(), "0".into()),
            ("browser_name".into(), "Chrome".into()),
            ("os_name".into(), "Windows".into()),
        ]);
    } else {
        pairs.push(("signature_timestamp".into(), timestamp.to_string()));
    }
    pairs
}

/// UTC ISO-8601（`new Date().toISOString()` 形状）：1970-01-01T00:00:00.000Z。
fn iso8601_utc(millis: i64) -> String {
    let days = millis.div_euclid(86_400_000);
    let secs = millis.rem_euclid(86_400_000) / 1000;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60,
        millis.rem_euclid(1000)
    )
}

/// UTC RFC-1123（`new Date().toUTCString()` 形状）：Thu, 01 Jan 1970 00:00:00 GMT。
fn rfc1123_utc(millis: i64) -> String {
    const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = millis.div_euclid(86_400_000);
    let secs = millis.rem_euclid(86_400_000) / 1000;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{}, {:02} {} {y:04} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[days.rem_euclid(7) as usize],
        d,
        MONTHS[(m - 1) as usize],
        secs / 3600,
        secs % 3600 / 60,
        secs % 60,
    )
}

/// 天数 → (年, 月, 日)，Hinnant civil_from_days（儒略日数 1970-01-01 = 0）。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn headers(
    credential: &WebCredential,
    base: &str,
    token: &str,
    signature: &str,
    chat_id: &str,
    fe_version: &str,
) -> Result<reqwest::header::HeaderMap> {
    let authorization = format!("Bearer {token}");
    let mut pairs: Vec<(&str, &str)> = vec![
        ("authorization", &authorization),
        ("x-fe-version", fe_version),
        ("x-signature", signature),
        ("content-type", "application/json"),
        ("accept", "*/*"),
        ("accept-language", "zh-CN,zh;q=0.9,en;q=0.8"),
        ("origin", base),
        ("user-agent", UA),
        (
            "sec-ch-ua",
            "\"Google Chrome\";v=\"133\", \"Chromium\";v=\"133\", \"Not A(Brand\";v=\"24\"",
        ),
        ("sec-ch-ua-mobile", "?0"),
        ("sec-ch-ua-platform", "\"Windows\""),
    ];
    let referer = format!("{base}/c/{chat_id}");
    pairs.push(("referer", &referer));
    if let Some(cookie) = credential.get("cookie") {
        pairs.push(("cookie", cookie));
    }
    Ok(util::header_map(&pairs))
}

/// 中国站新会话前置：`POST /api/v1/chats/new` 拿服务端会话 id
///（官网 ChatPage 发送前必做，真实浏览器轨迹 2026-12-04）。
async fn create_chat(provider: &WebProvider, base: &str, token: &str) -> Result<String> {
    let authorization = format!("Bearer {token}");
    let response = provider
        .client()
        .post(format!("{base}/api/v1/chats/new"))
        .headers(util::header_map(&[
            ("authorization", authorization.as_str()),
            ("accept", "application/json"),
            ("user-agent", UA),
        ]))
        .json(&json!({"chat": {"title": "新聊天", "messages": []}}))
        .send_with_cancel(provider.cancel_ref())
        .await?;
    let status = response.status();
    if status.as_u16() == 401 {
        return Err(LlmError::Web {
            kind: WebErrorKind::AuthExpired,
            message: "Z.ai 登录已失效，请重新登录".to_string(),
        });
    }
    // 非 2xx 走与 SSE 同一套状态分类（403 验证码/429 限流/其余按安全码
    // 提取）——语义不能被吞成「缺少会话 id」；非 2xx 响应里就算恰有字符串
    // id 也不采信。
    if !status.is_success() {
        return Err(sse::error_status(response, "Z.ai").await);
    }
    // 成功响应：有界严格读取后提取非空会话 id。
    let body = sse::read_body_strict(response, "Z.ai", 64 * 1024).await?;
    let value: Value = serde_json::from_str(&body)
        .map_err(|_| LlmError::BadResponse("Z.ai chats/new 响应解析失败".to_string()))?;
    value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| LlmError::BadResponse("Z.ai chats/new 缺少会话 id".to_string()))
}

async fn upload_file(
    provider: &WebProvider,
    base: &str,
    token: &str,
    media: &WebMedia,
) -> Result<Value> {
    provider.check_active()?;
    let part = reqwest::multipart::Part::bytes(media.bytes.clone())
        .file_name(media.name.clone())
        .mime_str(&media.mime)
        .map_err(|error| LlmError::Config(format!("附件 MIME 非法：{error}")))?;
    let form = reqwest::multipart::Form::new().part("file", part);
    provider.check_active()?;
    let response = provider
        .client()
        .post(format!("{base}/api/v1/files/"))
        .headers(util::header_map(&[
            ("authorization", &format!("Bearer {token}")),
            ("x-fe-version", FE_VERSION),
            ("origin", base),
            ("accept", "*/*"),
            ("user-agent", UA),
        ]))
        .multipart(form)
        .send_with_cancel(provider.cancel_ref())
        .await?;
    // 401 保持 AuthExpired（可进入续期/重登），其余非 2xx 才算上传失败；
    // 响应必须带非空文件 id，否则空 id 会被带进建会话与消息体（P1-02）。
    if response.status().as_u16() == 401 {
        return Err(LlmError::Web {
            kind: WebErrorKind::AuthExpired,
            message: "Z.ai 登录已失效，请重新登录".to_string(),
        });
    }
    if !response.status().is_success() {
        return Err(LlmError::Web {
            kind: WebErrorKind::UploadFailed,
            message: format!("Z.ai 上传失败（HTTP {}）", response.status().as_u16()),
        });
    }
    let body = read_capped_body(response, 256 * 1024).await;
    let uploaded: Value = serde_json::from_str(&body).map_err(|_| LlmError::Web {
        kind: WebErrorKind::UploadFailed,
        message: "Z.ai 上传响应不是 JSON".to_string(),
    })?;
    let file_id = uploaded
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if file_id.is_empty() {
        return Err(LlmError::Web {
            kind: WebErrorKind::UploadFailed,
            message: "Z.ai 上传响应缺少文件 id".to_string(),
        });
    }
    Ok(uploaded)
}

pub async fn refresh(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<WebCredential> {
    // `/api/v1/auths/` 会重新签发 token；带 cookie 调用可刷新。
    let base = credential_origin(credential)?;
    let token = credential.require("token", "token")?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .get(format!("{base}/api/v1/auths/"))
        .headers(util::header_map(&[
            ("authorization", &format!("Bearer {token}")),
            ("cookie", &format!("token={token}")),
            ("accept", "application/json"),
            ("user-agent", UA),
        ]))
        .send_with_cancel(cancel)
        .await?;
    if response.status().as_u16() == 401 {
        return Err(LlmError::Web {
            kind: WebErrorKind::AuthExpired,
            message: "Z.ai 登录已过期，请重新登录".to_string(),
        });
    }
    let value = util::read_json(response, "Z.ai", 64 * 1024).await?;
    let role = value.get("role").and_then(Value::as_str).unwrap_or("");
    if role == "guest" {
        return Err(LlmError::Web {
            kind: WebErrorKind::AuthExpired,
            message: "Z.ai 当前是游客态，请登录后再用".to_string(),
        });
    }
    let mut next = credential.clone();
    if let Some(new_token) = value.get("token").and_then(Value::as_str) {
        if !new_token.is_empty() {
            next.fields
                .insert("token".to_string(), new_token.to_string());
            next.expires_at = util::jwt_exp(new_token);
        }
    }
    next.updated_at = now_secs();
    Ok(next)
}

pub async fn catalog(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Vec<WebModel>> {
    let base = credential_origin(credential)?;
    let token = credential.require("token", "token")?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .get(format!("{base}/api/models"))
        .headers(util::header_map(&[
            ("authorization", &format!("Bearer {token}")),
            ("accept", "application/json"),
            ("user-agent", UA),
        ]))
        .send_with_cancel(cancel)
        .await?;
    let value = util::read_json(response, "Z.ai", 512 * 1024).await?;
    let list = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| LlmError::BadResponse("Z.ai 模型列表缺少 data".to_string()))?;
    let mut out = Vec::new();
    for entry in list {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        let display = entry.get("name").and_then(Value::as_str).unwrap_or(id);
        let caps = entry
            .get("info")
            .and_then(|info| info.get("meta"))
            .and_then(|meta| meta.get("info"))
            .and_then(|info| info.get("capabilities"))
            .and_then(Value::as_array);
        let has = |name: &str| {
            caps.map(|list| list.iter().any(|cap| cap.as_str() == Some(name)))
                .unwrap_or(false)
        };
        let vision = has("vision");
        let levels = if has("reasoning_effort") || has("think") {
            vec!["off".into(), "low".into(), "high".into(), "max".into()]
        } else {
            Vec::new()
        };
        out.push(WebModel {
            vendor_model: id.to_string(),
            canonical: canonical_id(WebVendor::Zai, id),
            label: format!("Z.ai · {display}"),
            vision,
            files: has("file_qa"),
            thinking_levels: levels,
            default_thinking: None,
            web_search: has("web_search"),
            context_length: 131_072,
            max_tokens: 8_192,
        });
    }
    if out.is_empty() {
        return Err(LlmError::BadResponse("Z.ai 模型列表为空".to_string()));
    }
    Ok(out)
}

pub async fn verify(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<bool> {
    let base = credential_origin(credential)?;
    let token = credential.require("token", "token")?;
    let url = format!("{base}/api/v1/auths/");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .get(&url)
        .headers(util::header_map(&[
            ("authorization", &format!("Bearer {token}")),
            ("accept", "application/json"),
        ]))
        .send_with_cancel(cancel)
        .await?;
    let status = response.status();
    if status.as_u16() == 401 {
        return Ok(false);
    }
    if !status.is_success() {
        // 网关/5xx 无法确认登录态：保留凭据。
        return Err(LlmError::BadStatus {
            status: status.as_u16(),
            body: format!("Z.ai 登录校验 GET {url} (upstream_error)"),
        });
    }
    let body = read_capped_body(response, 64 * 1024).await;
    let role = serde_json::from_str::<Value>(&body).ok().and_then(|value| {
        value
            .get("role")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    match role {
        Some(role) if !role.is_empty() => Ok(role != "guest"),
        // 200 但没有身份结构：无法确认，不能当作成功。
        _ => Err(LlmError::BadResponse(
            "Z.ai 身份校验响应缺少 role".to_string(),
        )),
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn noops() -> (OnText, OnReasoning) {
        (Arc::new(|_: &str| {}), Arc::new(|_: &str| {}))
    }

    #[test]
    fn legacy_credential_defaults_to_global_and_invalid_origin_fails_closed() {
        let mut credential = WebCredential::new(WebVendor::Zai, Default::default());
        assert_eq!(credential_origin(&credential).unwrap(), ZAI_GLOBAL_ORIGIN);
        let china = ZAI_CHINA_ORIGIN;
        credential
            .fields
            .insert("login_origin".into(), china.into());
        assert_eq!(credential_origin(&credential).unwrap(), china);
        for origin in ["https://zchat.z.ai.example.org", ""] {
            credential
                .fields
                .insert("login_origin".into(), origin.into());
            assert!(credential_origin(&credential).is_err());
        }
    }

    #[test]
    fn chat_endpoint_dispatches_by_login_origin() {
        let mut credential = WebCredential::new(WebVendor::Zai, Default::default());
        // 旧凭据（无 login_origin）默认国际站。
        assert_eq!(credential_origin(&credential).unwrap(), ZAI_GLOBAL_ORIGIN);
        assert_eq!(chat_api_path(false), "/api/v2/");

        credential
            .fields
            .insert("login_origin".into(), ZAI_GLOBAL_ORIGIN.into());
        assert_eq!(credential_origin(&credential).unwrap(), ZAI_GLOBAL_ORIGIN);

        // 中国站凭据走同源 /api 与独立 FE 版本（发送已接通，签名同国际站）。
        credential
            .fields
            .insert("login_origin".into(), ZAI_CHINA_ORIGIN.into());
        assert_eq!(credential_origin(&credential).unwrap(), ZAI_CHINA_ORIGIN);
        assert_eq!(chat_api_path(true), "/api/v2/");
        assert_eq!(fe_version(true), "prod-fe-1.2.68");
        assert_eq!(fe_version(false), FE_VERSION);
    }

    /// 固定向量：与调用方 Python 独立实现对拍（sortedPayload 为逗号分隔键值对，
    /// `Object.entries(l).join(",")` 的数组展开形状）。
    #[test]
    fn cn_signature_matches_reference_vector() {
        let signature = signature(
            "11111111-2222-4333-8444-555555555555",
            1_700_000_000_000,
            "11882c58-a4fb-495d-8063-7ec195fac406",
            "你好",
        );
        assert_eq!(
            signature,
            "4468b5f3c974e5979b547003ad485e358a42ec1024919dccf605d644d5cece4e"
        );
    }

    #[test]
    fn cn_query_pairs_cover_site_environment_fields() {
        let pairs = chat_query_pairs(
            true,
            1_700_000_000_000,
            "rid",
            "uid",
            "tok",
            "https://zchat.z.ai",
            "chat-1",
        );
        let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
        for key in [
            "timestamp",
            "requestId",
            "user_id",
            "version",
            "platform",
            "token",
            "user_agent",
            "language",
            "languages",
            "timezone",
            "cookie_enabled",
            "screen_width",
            "screen_height",
            "screen_resolution",
            "viewport_height",
            "viewport_width",
            "viewport_size",
            "color_depth",
            "pixel_ratio",
            "current_url",
            "pathname",
            "search",
            "hash",
            "host",
            "hostname",
            "protocol",
            "referrer",
            "title",
            "timezone_offset",
            "local_time",
            "utc_time",
            "is_mobile",
            "is_touch",
            "max_touch_points",
            "browser_name",
            "os_name",
        ] {
            assert!(keys.contains(&key), "missing query key {key}");
        }
        // ChatPage 第 6 实参把 signature_timestamp 追加在 urlParams 之后（CN 也有）。
        assert!(keys.contains(&"signature_timestamp"));
        let host = pairs
            .iter()
            .find(|(k, _)| k == "host")
            .map(|(_, v)| v.as_str());
        assert_eq!(host, Some("zchat.z.ai"));
    }

    #[test]
    fn international_query_pairs_keep_minimal_set() {
        let pairs = chat_query_pairs(
            false,
            1_700_000_000_000,
            "rid",
            "uid",
            "tok",
            "https://chat.z.ai",
            "chat-1",
        );
        let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
        assert!(keys.contains(&"signature_timestamp"));
        assert!(!keys.contains(&"screen_width"));
        assert!(!keys.contains(&"utc_time"));
    }

    #[test]
    fn utc_formatters_match_known_instants() {
        assert_eq!(iso8601_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc1123_utc(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(iso8601_utc(1_700_000_000_000), "2023-11-14T22:13:20.000Z");
        assert_eq!(
            rfc1123_utc(1_700_000_000_000),
            "Tue, 14 Nov 2023 22:13:20 GMT"
        );
        // 闰日：2024-02-29
        assert_eq!(iso8601_utc(1_709_164_800_000), "2024-02-29T00:00:00.000Z");
        // 毫秒非零
        assert_eq!(iso8601_utc(1_700_000_000_123), "2023-11-14T22:13:20.123Z");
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
    fn vendor_done_frame_completes() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        handle_data(
            &mut state,
            r#"{"data":{"data":{"done":true}}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(end_state(&state), StreamEnd::Completed);
    }

    #[test]
    fn business_error_wins_over_done() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        handle_data(
            &mut state,
            r#"{"data":{"data":{"done":true}}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"data":{"error":{"code":"rate_limit"}}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(end_state(&state), StreamEnd::BusinessError);
    }

    #[test]
    fn cn_legacy_completion_payloads_accumulate_and_emit_answer_deltas() {
        let mut state = StreamState::default();
        let emitted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = emitted.clone();
        let on_text: OnText =
            Arc::new(move |delta| captured.lock().unwrap().push(delta.to_owned()));
        let (_, on_reasoning) = noops();

        for payload in [
            r#"{"type":"chat:completion","data":{"scope":"legacy","phase":"thinking","delta_content":"thinking"}}"#,
            r#"{"type":"chat:completion","data":{"scope":"legacy","phase":"answer","delta_content":"first"}}"#,
            r#"{"type":"chat:completion","data":{"scope":"legacy","phase":"answer","delta_content":" second"}}"#,
        ] {
            handle_data(&mut state, payload, &on_text, &on_reasoning).unwrap();
        }
        assert_eq!(end_state(&state), StreamEnd::TransportClosed);
        assert_eq!(state.reasoning.as_deref(), Some("thinking"));
        assert_eq!(state.text, "first second");
        assert_eq!(*emitted.lock().unwrap(), ["first", " second"]);

        handle_data(
            &mut state,
            r#"{"type":"chat:completion","data":{"scope":"legacy","phase":"done","done":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(end_state(&state), StreamEnd::Completed);
    }

    #[test]
    fn cn_completion_payload_errors_preserve_business_or_protocol_classification() {
        let (on_text, on_reasoning) = noops();
        for (payload, kind) in [
            (
                r#"{"type":"chat:completion","data":{"error":{"code":"rate_limit"},"done":true}}"#,
                WebErrorKind::RateLimited,
            ),
            (
                r#"{"type":"chat:completion","data":{"error":{"code":"INTERNAL_ERROR"}}}"#,
                WebErrorKind::ProtocolAborted,
            ),
            (
                r#"{"type":"chat:completion","data":{"error":{"code":403}}}"#,
                WebErrorKind::Forbidden,
            ),
            ("{", WebErrorKind::ProtocolAborted),
        ] {
            let mut state = StreamState::default();
            handle_data(&mut state, payload, &on_text, &on_reasoning).unwrap();
            assert_eq!(state.error, Some(kind));
            assert_eq!(end_state(&state), StreamEnd::BusinessError);
        }
        // 中国站失效 token 的服务端表现：200 SSE 业务 403（非 HTTP 401）。
        // 特判只在 CN + 403 + 已观测文案三者同时成立时生效。
        let mut state = StreamState {
            china: true,
            ..Default::default()
        };
        handle_data(
            &mut state,
            r#"{"type":"chat:completion","data":{"error":{"code":403,"detail":"当前用户无法使用此模型"}}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(state.error, Some(WebErrorKind::AuthExpired));
        // 负例（站点标志显式设置、断言精确类别）：国际站同文案 → Forbidden；
        // CN 限流同文案 → RateLimited；CN 普通 403 权限文案 → Forbidden。
        // 都不按登录失效处理（避免误触发续期重发）。
        for (china, payload, kind) in [
            (
                false,
                r#"{"type":"chat:completion","data":{"error":{"code":403,"detail":"当前用户无法使用此模型"}}}"#,
                WebErrorKind::Forbidden,
            ),
            (
                true,
                r#"{"type":"chat:completion","data":{"error":{"code":"rate_limit","detail":"当前用户无法使用此模型"}}}"#,
                WebErrorKind::RateLimited,
            ),
            (
                true,
                r#"{"type":"chat:completion","data":{"error":{"code":403,"detail":"当前用户无权访问此模型"}}}"#,
                WebErrorKind::Forbidden,
            ),
        ] {
            let mut state = StreamState {
                china,
                ..Default::default()
            };
            handle_data(&mut state, payload, &on_text, &on_reasoning).unwrap();
            assert_eq!(state.error, Some(kind));
            assert_eq!(end_state(&state), StreamEnd::BusinessError);
        }
    }

    #[test]
    fn length_stop_is_recorded() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        handle_data(
            &mut state,
            r#"{"data":{"finish_reason":"length"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(state.vendor_stop.as_deref(), Some("length"));
    }
}
