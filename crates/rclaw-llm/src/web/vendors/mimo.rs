//! 小米 MiMo（mimo.mi.com/studio）适配器。
//!
//! 协议依据：`work_tmp/webproto/mimo.md`（2026-11-30）。
//! - 三个 cookie（xiaomichatbot_serviceToken/userId/xiaomichatbot_ph）即凭据，
//!   无签名头；URL 参数 xiaomichatbot_ph 用去引号裸值（2026-12-05 官网实测）；
//! - 聊天 `POST /open-apis/react/chat`，msgId/conversationId 为 32 位 hex；
//! - 单一 `query` 字段承载 JSON 载荷；
//! - SSE：`event: message/finish/error/usage/dialogId`，`[DONE]` 结束；
//! - 图片：genUploadInfo → PUT → parse → multiMedias。
//!
//! 2026-12-09 官网实测：站点已整体迁到 `mimo.mi.com`（原 `aistudio.xiaomimimo.com`
//! 全部端点 302 到 `mimo.mi.com/studio/open-apis/*`；reqwest 跨 host 重定向会剥
//! Cookie 头，跟着重定向走凭据必丢）——BASE 直接钉到新域的 `/studio` 前缀，
//! 五处端点（react/chat、genUploadInfo、parse、bot/config、user/mi/get）路径不变。

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::util::SendWithCancel as _;
use crate::error::{LlmError, Result};
use crate::provider::{OnReasoning, OnText};

use super::super::projection::{WebMedia, WebPrompt};
use super::super::sse::{self, Control, SseLimits};
use super::super::{
    catalog::canonical_id, StreamEnd, WebCredential, WebErrorKind, WebModel, WebProvider, WebReply,
    WebVendor,
};
use super::util;

const BASE: &str = "https://mimo.mi.com/studio";
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";

pub async fn chat(
    provider: &WebProvider,
    prompt: &WebPrompt,
    on_text: OnText,
    on_reasoning: OnReasoning,
) -> Result<WebReply> {
    provider.check_active()?;
    let credential = provider.credential();
    // 2026-12-05 官网实测：URL 参数必须是去引号裸值（登录存储值带字面双引号，
    // 带引号直接 401；cookie 头按存储原样发没问题）。剥引号**只**在发送边界
    // 做一次（r2-P2：凭据字段存原始值，幂等）；ph 优先取已存聊天 Cookie 头
    // 里的值（r3-P2：与请求头同源，旧凭据两处异源不再错配），缺失才用独立
    // 字段兜底；两处皆无先报错再发，不发省略必要参数的请求。
    let ph = util::strip_wrap_quotes(&chat_ph(credential)).to_string();
    if ph.is_empty() {
        // r5-P2/r6-P2：材料不完整 ≠ 登录失效——AuthExpired 会被自动续期入口
        // 清凭据（MiMo 无刷新接口，refresh 再报 AuthExpired → 整份凭据被清），
        // 而身份/配置 Cookie 可能仍有效。MaterialIncomplete：确定要重登、
        // 重试无意义，但凭据保留不清除。
        return Err(LlmError::Web {
            kind: WebErrorKind::MaterialIncomplete,
            message: "MiMo 登录材料缺少 xiaomichatbot_ph，请重新登录".to_string(),
        });
    }

    let mut multi_medias = Vec::new();
    if !prompt.media.is_empty() {
        if !provider.model().vision && !provider.model().files {
            return Err(LlmError::Web {
                kind: WebErrorKind::Unavailable,
                message: format!("MiMo 模型 {} 不支持图片", provider.model().vendor_model),
            });
        }
        for media in &prompt.media {
            multi_medias.push(upload(provider, media).await?);
        }
    }

    // 2026-12-05 官网实测（react/chat 200）：body 只有 6 键，query 是**纯文本
    // 原文**（JSON 信封会被模型当字面文本）；modelConfig 只带
    // webSearchStatus/model（官网不发 enableThinking/reasoning_effort，是否思考
    // 由服务端模型自定，reasoningContent 照常分帧）。
    let model_config = json!({
        "webSearchStatus": if provider.search() { "enabled" } else { "disabled" },
        "model": provider.model().vendor_model,
    });

    let body = json!({
        "msgId": util::uuid_simple(),
        "conversationId": util::uuid_simple(),
        "query": prompt.plain_text(),
        "isEditedQuery": false,
        "modelConfig": model_config,
        "multiMedias": multi_medias
    });

    provider.check_active()?;

    let response = provider
        .client()
        .post(format!(
            "{BASE}/open-apis/react/chat{}",
            if ph.is_empty() {
                String::new()
            } else {
                format!("?xiaomichatbot_ph={}", util::form_encode(&ph))
            }
        ))
        .headers(headers(credential, "cookie_chat")?)
        .json(&body)
        .send_with_cancel(provider.cancel_ref())
        .await?;
    if response.status().as_u16() == 401 {
        return Err(LlmError::Web {
            kind: WebErrorKind::AuthExpired,
            message: "MiMo 登录已失效，请重新登录".to_string(),
        });
    }
    let response = sse::ensure_success(response, "MiMo").await?;

    let mut state = StreamState::default();
    sse::read_sse_with(response, SseLimits::default(), false, false, |event| {
        handle_event(
            &mut state,
            event.event.as_str(),
            event.data.trim(),
            &on_text,
            &on_reasoning,
        )
    })
    .await?;

    let end = end_state(&state);
    Ok(WebReply {
        text: state.text,
        reasoning: state.reasoning,
        usage: state.usage,
        end,
        vendor_stop: state.vendor_stop,
        error: state.error,
        vendor_code: None,
    })
}

/// 单帧归约：`[DONE]` 只是传输分隔符，业务完成只认 `event: finish`。
fn handle_event(
    state: &mut StreamState,
    event: &str,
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
    state.apply(event, &value, on_text, on_reasoning);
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
    usage: Option<rclaw_core::TokenUsage>,
}

impl StreamState {
    fn apply(&mut self, event: &str, value: &Value, on_text: &OnText, on_reasoning: &OnReasoning) {
        // 截断优先于成功终止（§15.6）：任何厂商的 length/max_tokens 停止都不落库。
        if self.vendor_stop.is_none() && util::length_stop(value) {
            self.vendor_stop = Some("length".to_string());
        }
        match event {
            "finish" => {
                self.done = true;
            }
            "error" => {
                self.business_error = true;
                let content = value.get("content").and_then(Value::as_str).unwrap_or("");
                self.error = Some(util::classify_code(content).unwrap_or(WebErrorKind::Forbidden));
            }
            "quota_alert" => {
                self.business_error = true;
                self.error = Some(WebErrorKind::QuotaExhausted);
            }
            "sensitive_query" | "sensitive_title" => {
                // 截断原因保留最高优先级：已记录的 length 不被过滤事件覆盖。
                if self.vendor_stop.is_none() {
                    self.vendor_stop = Some("content_filter".to_string());
                }
            }
            "usage" => {
                let prompt_tokens = value
                    .get("promptTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let completion_tokens = value
                    .get("completionTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.usage = Some(rclaw_core::TokenUsage {
                    prompt_tokens,
                    completion_tokens,
                    total_tokens: prompt_tokens + completion_tokens,
                });
            }
            _ => {
                if let Some(content) = value.get("reasoningContent").and_then(Value::as_str) {
                    if !content.is_empty() {
                        self.reasoning
                            .get_or_insert_with(String::new)
                            .push_str(content);
                        on_reasoning(content);
                    }
                }
                if let Some(content) = value.get("content").and_then(Value::as_str) {
                    if !content.is_empty() {
                        self.text.push_str(content);
                        on_text(content);
                    }
                }
            }
        }
    }
}

/// 请求头按**用途**取对应端点的 Cookie 材料（R20-06）：身份/配置/聊天互不混用。
/// 发送用 ph（r3-P2）：优先从已存聊天 Cookie 头（`cookie_chat`，与实际请求
/// 头同源）解析 `xiaomichatbot_ph`，缺失才回退独立字段；原始值原样返回，
/// 剥引号由调用方在发送边界做。
fn chat_ph(credential: &WebCredential) -> String {
    // 头里**存在**该键即以其值为准（r4-P2：显式空值也采用，让发送前的空值
    // 守卫拦下，而不是回退异源字段继续发）；键缺失才回退独立字段。
    let header = credential.get("cookie_chat").unwrap_or_default();
    let found = header
        .split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| name.trim() == "xiaomichatbot_ph")
        .map(|(_, value)| value.trim().to_string());
    found.unwrap_or_else(|| {
        credential
            .get("xiaomichatbot_ph")
            .unwrap_or_default()
            .to_string()
    })
}

fn headers(
    credential: &WebCredential,
    purpose: &'static str,
) -> Result<reqwest::header::HeaderMap> {
    let cookie = credential.require(purpose, "端点 Cookie")?;
    Ok(util::header_map(&[
        ("accept", "*/*"),
        ("content-type", "application/json"),
        ("origin", BASE),
        ("referer", &format!("{BASE}/")),
        ("user-agent", UA),
        ("x-timezone", "Asia/Shanghai"),
        ("cookie", cookie),
    ]))
}

async fn upload(provider: &WebProvider, media: &WebMedia) -> Result<Value> {
    provider.check_active()?;
    // R16-06：规则为空 = 上传能力关闭，**在 prepare 请求之前**拒绝——
    // genUploadInfo 是有副作用的厂商端点，不能在注定失败的上传里先打一发。
    {
        const MIMO_UPLOAD_RULES: &[util::UploadTargetRule] = &[];
        if MIMO_UPLOAD_RULES.is_empty() {
            return Err(upload_error(
                "MiMo 附件上传尚未通过真实账号验收（缺少获准目的地规则），已关闭该能力",
            ));
        }
    }
    let credential = provider.credential();
    let ph = credential.get("xiaomichatbot_ph").unwrap_or("");
    let file_name = format!(
        "{}.{}",
        util::uuid_simple(),
        media
            .name
            .rsplit_once('.')
            .map(|(_, ext)| ext)
            .unwrap_or("bin")
    );
    provider.check_active()?;
    let response = provider
        .client()
        .post(format!(
            "{BASE}/open-apis/resource/genUploadInfo?xiaomichatbot_ph={}",
            util::form_encode(ph)
        ))
        .headers(headers(credential, "cookie_chat")?)
        .json(&json!({"fileName": file_name}))
        .send_with_cancel(provider.cancel_ref())
        .await?;
    let value = util::read_json(response, "MiMo", 64 * 1024).await?;
    let upload_url = util::str_at(&value, &["data", "uploadUrl"])
        .ok_or_else(|| upload_error("MiMo 上传信息缺少 uploadUrl"))?;
    let resource_url = util::str_at(&value, &["data", "resourceUrl"])
        .ok_or_else(|| upload_error("MiMo 上传信息缺少 resourceUrl"))?;
    let object_name = util::str_at(&value, &["data", "objectName"])
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| upload_error("MiMo 上传信息缺少 objectName"))?;

    // 上传目标只能落在**已验收的精确规则**内（origin + bucket 路径前缀 + 签名方案）。
    // 规则为空 = 尚未用真实账号验收过任何目的地 → 该厂商的附件上传关闭，
    // 而不是拿 prepare 响应自证（A10）。
    const MIMO_UPLOAD_RULES: &[util::UploadTargetRule] = &[];
    let Some((target, parsed_url)) = util::derive_upload_target(upload_url, MIMO_UPLOAD_RULES)
    else {
        return Err(upload_error(
            "MiMo 附件上传尚未通过真实账号验收（缺少获准目的地规则），已关闭该能力",
        ));
    };
    // 对象 key 必须按段精确匹配路径尾部（不同父路径的同名 key 一律拒绝）。
    if !util::object_path_matches(&parsed_url, object_name) {
        return Err(upload_error("MiMo 上传地址与准备响应的对象路径不一致"));
    }
    // 上传必须发生在**同一账号**下：把稳定账号指纹绑进授权（R14-02/A10）。
    let account_fingerprint = crate::web::catalog::account_fingerprint(WebVendor::Mimo, credential);
    let grant_id = util::uuid_simple();
    util::register_upload_grant(
        &grant_id,
        util::UploadGrant {
            method: "PUT".to_string(),
            url: parsed_url.as_str().to_string(),
            vendor: "mimo-web".to_string(),
            send_id: media.send_id.clone(),
            upload_id: media.upload_id.clone(),
            origin: target.origin,
            bucket_path: target.bucket_path,
            object_name: target.object_name,
            signature_scheme: target.signature_scheme,
            account_fingerprint: account_fingerprint.clone(),
        },
    );
    if !util::consume_upload_grant(
        &grant_id,
        "PUT",
        parsed_url.as_str(),
        "mimo-web",
        &media.send_id,
        &media.upload_id,
        &account_fingerprint,
    ) {
        return Err(upload_error("MiMo 上传授权缺失，拒绝上传"));
    }
    provider.check_active()?;
    // 长上传按 64KiB 分块，每块检查撤销；发送点本身也复核令牌（§19.1）。
    let payload = bytes::Bytes::from(media.bytes.clone());
    let total = payload.len();
    let cancel = provider.cancel_ref().cloned();
    let stream = futures::stream::unfold((payload, 0usize), move |(payload, offset)| {
        let cancel = cancel.clone();
        async move {
            if cancel
                .as_ref()
                .map(|token| token.is_cancelled())
                .unwrap_or(false)
            {
                return Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "upload cancelled",
                    )),
                    (payload, offset),
                ));
            }
            if offset >= payload.len() {
                return None;
            }
            let end = (offset + 64 * 1024).min(payload.len());
            Some((Ok(payload.slice(offset..end)), (payload, end)))
        }
    });
    let put = provider
        .client()
        .put(parsed_url)
        .header("content-type", "application/octet-stream")
        .header("content-length", total)
        .body(reqwest::Body::wrap_stream(stream))
        .send_with_cancel(provider.cancel_ref())
        .await?;
    if !put.status().is_success() {
        return Err(upload_error(&format!(
            "MiMo 上传 PUT 失败（HTTP {}）",
            put.status().as_u16()
        )));
    }

    let mut parsed = Value::Null;
    for attempt in 0..5 {
        provider.check_active()?;
        let response = provider.client()
            .post(format!(
                "{BASE}/open-apis/resource/parse?fileUrl={}&objectName={}&model={}&xiaomichatbot_ph={}",
                util::form_encode(resource_url),
                util::form_encode(object_name),
                util::form_encode(&provider.model().vendor_model),
                util::form_encode(ph)
            ))
            .headers(headers(credential, "cookie_chat")?)
            .json(&json!({}))
            .send_with_cancel(provider.cancel_ref())
            .await?;
        let value = util::read_json(response, "MiMo", 128 * 1024).await?;
        if value.get("code").and_then(Value::as_i64).unwrap_or(-1) == 0 {
            parsed = value;
            break;
        }
        if attempt == 4 {
            return Err(upload_error("MiMo 附件解析失败"));
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let id = util::str_at(&parsed, &["data", "id"]).unwrap_or("");
    Ok(json!({
        "mediaType": media_kind(&media.mime),
        "fileUrl": resource_url,
        "compressedVideoUrl": "",
        "audioTrackUrl": "",
        "name": &media.name,
        "size": media.bytes.len(),
        "status": "completed",
        "objectName": object_name,
        "tokenUsage": parsed.get("data").and_then(|data| data.get("tokenUsage")).cloned().unwrap_or(json!(0)),
        "url": id
    }))
}

fn media_kind(mime: &str) -> &'static str {
    if mime.starts_with("image/") {
        "image"
    } else if mime.starts_with("video/") {
        "video"
    } else if mime.starts_with("audio/") {
        "audio"
    } else {
        "file"
    }
}

fn upload_error(message: &str) -> LlmError {
    LlmError::Web {
        kind: WebErrorKind::UploadFailed,
        message: message.to_string(),
    }
}

pub async fn refresh(_credential: &WebCredential) -> Result<WebCredential> {
    Err(LlmError::Web {
        kind: WebErrorKind::AuthExpired,
        message: "MiMo 没有刷新接口，请重新登录".to_string(),
    })
}

pub async fn catalog(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Vec<WebModel>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .get(format!("{BASE}/open-apis/bot/config"))
        .headers(headers(credential, "cookie_config")?)
        .send_with_cancel(cancel)
        .await?;
    let value = util::read_json(response, "MiMo", 512 * 1024).await?;
    let mut ids: Vec<(String, String, bool)> = Vec::new();
    collect_models(&value, &mut ids);
    if ids.is_empty() {
        return Err(LlmError::BadResponse("MiMo 模型列表为空".to_string()));
    }
    Ok(ids
        .into_iter()
        .map(|(id, label, vision)| WebModel {
            canonical: canonical_id(WebVendor::Mimo, &id),
            vendor_model: id,
            label: format!("MiMo · {label}"),
            vision,
            files: true,
            // 2026-12-05 三变体实测（19702 登录态直发）：react/chat 的
            // enableThinking:false 被服务端忽略（照样返回思考帧），官网配置
            // thinkingDefaultOn:true / showThinking:false——思考强制开、官网
            // 也不提供关闭开关。发布任何档位都是假承诺（选「关闭」无效），
            // 发布空档位 = 思考不可调，选择器隐藏该控件。
            thinking_levels: Vec::new(),
            default_thinking: None,
            web_search: true,
            context_length: 131_072,
            max_tokens: 8_192,
        })
        .collect())
}

fn collect_models(value: &Value, out: &mut Vec<(String, String, bool)>) {
    // 目录形状在 bundle 中不固定：递归收集带 model/modelId/id 的对象。
    fn walk(value: &Value, out: &mut Vec<(String, String, bool)>) {
        match value {
            Value::Array(list) => {
                for item in list {
                    walk(item, out);
                }
            }
            Value::Object(map) => {
                let id = map
                    .get("model")
                    .or_else(|| map.get("modelId"))
                    .or_else(|| map.get("id"))
                    .and_then(Value::as_str);
                if let Some(id) = id {
                    if id.len() > 2 && map.contains_key("name") || map.contains_key("displayName") {
                        let label = map
                            .get("name")
                            .or_else(|| map.get("displayName"))
                            .and_then(Value::as_str)
                            .unwrap_or(id);
                        let vision = map.get("vision").and_then(Value::as_bool).unwrap_or(false);
                        out.push((id.to_string(), label.to_string(), vision));
                    }
                }
                for child in map.values() {
                    walk(child, out);
                }
            }
            _ => {}
        }
    }
    walk(value, out);
    // 真去重（2026-12-05 真机缺陷）：同一 id 在 config 里会出现在多个块（默认
    // 模型引用 + 列表条目，不相邻），`Vec::dedup_by` 只压相邻重复——跨块重复
    // 漏进 live 目录，选择器两行同 id 同时命中选中判定（option.model ===
    // state.model.model）且 React key 重复。按首现保留。
    let mut seen = std::collections::BTreeSet::new();
    out.retain(|(id, _, _)| seen.insert(id.clone()));
}

pub async fn verify(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<bool> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .get(format!("{BASE}/open-apis/user/mi/get"))
        .headers(headers(credential, "cookie_identity")?)
        .send_with_cancel(cancel)
        .await?;
    let status = response.status();
    if status.as_u16() == 401 {
        return Ok(false);
    }
    if !status.is_success() {
        return Err(LlmError::BadStatus {
            status: status.as_u16(),
            body: "upstream_error".to_string(),
        });
    }
    let body = sse::read_capped_body(response, 64 * 1024).await;
    let value = serde_json::from_str::<Value>(&body)
        .map_err(|_| LlmError::BadResponse("MiMo 身份校验响应不可解析".to_string()))?;
    let identity = value.get("data").unwrap_or(&value);
    let has_identity = super::has_account_identity(identity);
    if has_identity {
        Ok(true)
    } else {
        Err(LlmError::BadResponse(
            "MiMo 身份校验响应缺少账号信息".to_string(),
        ))
    }
}

#[allow(dead_code)]
fn unused(_: Instant, _: &str) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    #[test]
    fn chat_ph_prefers_the_chat_cookie_header_source() {
        // r3-P2：发送用 ph 与请求 Cookie 头同源；旧凭据两处异源时以 cookie_chat
        // 为准，cookie_chat 缺失才回退独立字段，两处皆无为空（发送前报错）。
        let mut fields = BTreeMap::new();
        fields.insert(
            "cookie_chat".to_string(),
            "a=1; xiaomichatbot_ph=\"from-chat\"".to_string(),
        );
        fields.insert("xiaomichatbot_ph".to_string(), "from-field".to_string());
        let credential = WebCredential::new(WebVendor::Mimo, fields);
        assert_eq!(chat_ph(&credential), "\"from-chat\"");

        let mut fields = BTreeMap::new();
        fields.insert("cookie_chat".to_string(), "a=1".to_string());
        fields.insert("xiaomichatbot_ph".to_string(), "from-field".to_string());
        let credential = WebCredential::new(WebVendor::Mimo, fields);
        assert_eq!(chat_ph(&credential), "from-field");

        let mut fields = BTreeMap::new();
        fields.insert(
            "cookie_chat".to_string(),
            "xiaomichatbot_ph=\"quoted\"".to_string(),
        );
        let credential = WebCredential::new(WebVendor::Mimo, fields);
        assert_eq!(chat_ph(&credential), "\"quoted\"");

        // r4-P2：头里显式空值也算「找到」，不回退异源字段——空值交给发送前
        // 的守卫拦下（否则 URL 带字段值、请求头带空值，绕过守卫）。
        let mut fields = BTreeMap::new();
        fields.insert(
            "cookie_chat".to_string(),
            "a=1; xiaomichatbot_ph=".to_string(),
        );
        fields.insert("xiaomichatbot_ph".to_string(), "from-field".to_string());
        let credential = WebCredential::new(WebVendor::Mimo, fields);
        assert_eq!(chat_ph(&credential), "");

        // 引号内空值同样采用头里的值（剥引号后为空 → 守卫拦截）。
        let mut fields = BTreeMap::new();
        fields.insert(
            "cookie_chat".to_string(),
            "xiaomichatbot_ph=\"\"".to_string(),
        );
        fields.insert("xiaomichatbot_ph".to_string(), "from-field".to_string());
        let credential = WebCredential::new(WebVendor::Mimo, fields);
        assert_eq!(chat_ph(&credential), "\"\"");

        // 值内含 `=`：split_once 只切第一个等号，值原样保留。
        let mut fields = BTreeMap::new();
        fields.insert(
            "cookie_chat".to_string(),
            "xiaomichatbot_ph=\"abc==\"".to_string(),
        );
        let credential = WebCredential::new(WebVendor::Mimo, fields);
        assert_eq!(chat_ph(&credential), "\"abc==\"");

        let credential = WebCredential::new(WebVendor::Mimo, Default::default());
        assert_eq!(chat_ph(&credential), "");
    }

    fn noops() -> (OnText, OnReasoning) {
        (Arc::new(|_: &str| {}), Arc::new(|_: &str| {}))
    }

    #[test]
    fn collect_models_dedupes_non_adjacent_duplicate_ids() {
        // 2026-12-05 真机缺陷：同一 model id 出现在 config 的两个块（默认模型
        // 引用 + 列表条目，不相邻）——旧 `dedup_by` 只压相邻重复，live 目录
        // 出现两行同 id，选择器双选中。回归：跨块重复按首现保留。
        let config = json!({
            "data": {
                "defaultModel": {"model": "mimo-v2.6-flash", "name": "默认"},
                "version": 3,
                "models": [
                    {"model": "mimo-v2.6-pro", "name": "Pro"},
                    {"model": "mimo-v2.6-flash", "name": "Flash"}
                ]
            }
        });
        let mut ids = Vec::new();
        collect_models(&config, &mut ids);
        let mut seen = std::collections::BTreeSet::new();
        for (id, _, _) in &ids {
            assert!(seen.insert(id.clone()), "重复 id：{id}");
        }
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0].0, "mimo-v2.6-flash");
        assert_eq!(ids[0].1, "默认");
        assert_eq!(ids[1].0, "mimo-v2.6-pro");
    }

    #[test]
    fn done_marker_alone_is_transport_close() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        let control =
            handle_event(&mut state, "message", "[DONE]", &on_text, &on_reasoning).unwrap();
        assert!(matches!(control, Control::Stop));
        assert_eq!(end_state(&state), StreamEnd::TransportClosed);
    }

    #[test]
    fn finish_event_completes() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        handle_event(&mut state, "finish", "{}", &on_text, &on_reasoning).unwrap();
        assert_eq!(end_state(&state), StreamEnd::Completed);
    }

    #[test]
    fn error_event_wins_over_finish() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        handle_event(&mut state, "finish", "{}", &on_text, &on_reasoning).unwrap();
        handle_event(
            &mut state,
            "error",
            r#"{"content":"frequent"}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(end_state(&state), StreamEnd::BusinessError);
    }
}
