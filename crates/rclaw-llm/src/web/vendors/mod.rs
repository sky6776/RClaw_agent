//! 逐厂商适配器分派。
//!
//! 每个适配器实现同一组入口：
//! - `chat(provider, prompt, on_text, on_reasoning) -> WebReply`：文本/图片一轮；
//! - `refresh(credential) -> WebCredential`：token 轮换（cookie 型厂商返回 AuthExpired）；
//! - `catalog(credential) -> Vec<WebModel>`：账号可用模型全量目录；
//! - `verify(credential) -> bool`：身份/登录态校验（启动与过期判定）。

use crate::error::{LlmError, Result};
use crate::provider::{OnReasoning, OnText};

use super::projection::WebPrompt;
use super::{WebCredential, WebModel, WebProvider, WebReply, WebVendor};
use util::SendWithCancel as _;

pub mod deepseek;
pub mod glm;
pub mod kimi;
pub mod mimo;
pub mod minimax;
pub mod util;
pub mod yuanbao;
pub mod zai;

pub async fn chat(
    provider: &WebProvider,
    prompt: &WebPrompt,
    on_text: OnText,
    on_reasoning: OnReasoning,
) -> Result<WebReply> {
    provider.check_active()?;
    match provider.model().vendor() {
        WebVendor::DeepSeek => deepseek::chat(provider, prompt, on_text, on_reasoning).await,
        WebVendor::Glm => glm::chat(provider, prompt, on_text, on_reasoning).await,
        WebVendor::Kimi => kimi::chat(provider, prompt, on_text, on_reasoning).await,
        WebVendor::Yuanbao => yuanbao::chat(provider, prompt, on_text, on_reasoning).await,
        WebVendor::Mimo => mimo::chat(provider, prompt, on_text, on_reasoning).await,
        WebVendor::Minimax => minimax::chat(provider, prompt, on_text, on_reasoning).await,
        WebVendor::Zai => zai::chat(provider, prompt, on_text, on_reasoning).await,
    }
}

pub async fn refresh(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<WebCredential> {
    let vendor = credential.vendor()?;
    match vendor {
        WebVendor::Glm => glm::refresh(credential, cancel).await,
        WebVendor::Kimi => kimi::refresh(credential, cancel).await,
        WebVendor::Zai => zai::refresh(credential, cancel).await,
        vendor => Err(LlmError::Web {
            kind: super::WebErrorKind::AuthExpired,
            message: format!("{} 没有刷新接口，请重新登录", vendor.label()),
        }),
    }
}

pub async fn catalog(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Vec<WebModel>> {
    let vendor = credential.vendor()?;
    match vendor {
        // DeepSeek 没有模型列表：固定 model_type 三档。
        WebVendor::DeepSeek => Ok(super::catalog::builtin_catalog(WebVendor::DeepSeek)),
        WebVendor::Glm => glm::catalog(credential, cancel).await,
        WebVendor::Kimi => kimi::catalog(credential, cancel).await,
        WebVendor::Yuanbao => yuanbao::catalog(credential, cancel).await,
        WebVendor::Mimo => mimo::catalog(credential, cancel).await,
        WebVendor::Minimax => minimax::catalog(credential, cancel).await,
        WebVendor::Zai => zai::catalog(credential, cancel).await,
    }
}

pub async fn verify(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<bool> {
    let vendor = credential.vendor()?;
    match vendor {
        WebVendor::DeepSeek => Ok(deepseek_verify_identity(credential, cancel)
            .await?
            .is_some()),
        WebVendor::Glm => glm::verify(credential, cancel, false).await,
        WebVendor::Kimi => kimi::verify(credential, cancel).await,
        WebVendor::Yuanbao => yuanbao::verify(credential, cancel).await,
        WebVendor::Mimo => mimo::verify(credential, cancel).await,
        WebVendor::Minimax => minimax::verify(credential, cancel).await,
        WebVendor::Zai => zai::verify(credential, cancel).await,
    }
}

/// 新登录等待匿名态过渡，并可用本次身份响应补全凭据中的账号 ID。
pub async fn verify_for_login(
    credential: &mut WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<bool> {
    let identity = match credential.vendor()? {
        WebVendor::DeepSeek => deepseek_verify_identity(credential, cancel).await?,
        WebVendor::Kimi => kimi::verify_identity(credential, cancel).await?,
        WebVendor::Glm => return glm::verify_for_login(credential, cancel).await,
        WebVendor::Minimax => return minimax::verify_for_login(credential, cancel).await,
        _ => return verify(credential, cancel).await,
    };
    let Some(identity) = identity else {
        return Ok(false);
    };
    if let Some(user_id) = identity.user_id {
        credential.fields.insert("user_id".to_string(), user_id);
    }
    Ok(true)
}

struct VerifiedIdentity {
    user_id: Option<String>,
}

fn valid_account_id(item: &serde_json::Value) -> bool {
    match item {
        serde_json::Value::Number(number) => number.as_u64().map(|id| id > 0).unwrap_or(false),
        serde_json::Value::String(text) => {
            let text = text.trim();
            // 哨兵词不是账号 id（各厂商标识位常见 null/undefined 的字符串化）。
            const SENTINELS: &[&str] = &[
                "0",
                "-",
                "--",
                "nan",
                "null",
                "nil",
                "undefined",
                "none",
                "guest",
                "anonymous",
                "false",
                "true",
            ];
            if text.is_empty()
                || SENTINELS
                    .iter()
                    .any(|sentinel| text.eq_ignore_ascii_case(sentinel))
            {
                return false;
            }
            // 纯数字字符串必须为正（"-1"/"+0" 等不是有效账号 id）。
            if text
                .chars()
                .all(|ch| ch.is_ascii_digit() || ch == '-' || ch == '+')
            {
                return text.parse::<i64>().map(|id| id > 0).unwrap_or(false);
            }
            // 数值形态但带小数点（"1.0"/"-1.5"）同样不是账号 id。
            if text
                .chars()
                .all(|ch| ch.is_ascii_digit() || ch == '-' || ch == '+' || ch == '.')
            {
                return false;
            }
            // 非数字串：限定账号 id 的字符集与长度（拒绝空白/控制字符/非 ASCII）。
            text.chars().any(|ch| ch.is_ascii_alphanumeric())
                && text.len() <= 128
                && text.chars().all(|ch| {
                    ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | ':' | '@')
                })
        }
        _ => false,
    }
}

fn verified_user_id(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        let id = value.get(*key).filter(|id| valid_account_id(id))?;
        Some(match id.as_str() {
            Some(id) => id.trim().to_owned(),
            None => id.to_string(),
        })
    })
}

/// 登录页/localStorage 带出的 realUserID 形态校验：纯数字、6–20 位、
/// 数值 > 0（拒绝 "0"/"00"/超长垃圾串；MiniMax CN 已观测为 18 位非零数字串）。
pub(crate) fn valid_real_user_id(id: &str) -> bool {
    let id = id.trim();
    (6..=20).contains(&id.len())
        && id.bytes().all(|byte| byte.is_ascii_digit())
        && id.parse::<u128>().is_ok_and(|value| value > 0)
}

/// 响应里是否存在可验证的账号身份字段（id/email/phone/name 任一非空标量）。
pub(crate) fn has_account_identity(value: &serde_json::Value) -> bool {
    const ID_KEYS: &[&str] = &["id", "user_id", "userId", "uid", "uin"];
    if ID_KEYS
        .iter()
        .any(|key| value.get(*key).is_some_and(valid_account_id))
    {
        return true;
    }
    let valid_email = |item: &serde_json::Value| match item {
        serde_json::Value::String(text) => {
            let text = text.trim();
            if text.chars().any(char::is_whitespace) {
                return false;
            }
            let mut parts = text.split('@');
            let local = parts.next().unwrap_or("");
            let domain = parts.next().unwrap_or("");
            // 域名至少两段、每段非空，且末段是字母 TLD（拒绝 ".b" / ".." / "a." 之类）。
            let labels: Vec<&str> = domain.split('.').collect();
            labels.len() >= 2
                && parts.next().is_none()
                && !local.is_empty()
                && local.len() <= 64
                && local
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+'))
                && labels.iter().all(|label| {
                    !label.is_empty()
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
                })
                && labels
                    .last()
                    .map(|tld| tld.chars().all(|ch| ch.is_ascii_alphabetic()) && tld.len() >= 2)
                    .unwrap_or(false)
                && !text.chars().all(|ch| ch.is_ascii_digit())
        }
        _ => false,
    };
    let valid_phone = |item: &serde_json::Value| match item {
        serde_json::Value::String(text) => {
            let digits: String = text.chars().filter(|ch| ch.is_ascii_digit()).collect();
            (6..=20).contains(&digits.len())
                && text
                    .chars()
                    .all(|ch| ch.is_ascii_digit() || ch == '+' || ch == '-' || ch == ' ')
        }
        _ => false,
    };
    ["email"]
        .iter()
        .any(|key| value.get(*key).map(valid_email).unwrap_or(false))
        || ["phone", "mobile", "tel"]
            .iter()
            .any(|key| value.get(*key).map(valid_phone).unwrap_or(false))
}

/// 游客标记的类型化读取：字段存在但不是布尔 → 响应结构未知（不得当未登录成功）。
pub(crate) fn guest_flag(value: &serde_json::Value) -> Result<Option<bool>> {
    // 层级不是对象时 `.get()` 会静默返回 None，把「结构未知」当成「没有这个字段」；
    // 结构异常一律按 BadResponse，不得据此判定账号身份（A16 / R16 P0）。
    if !value.is_object() {
        return Err(LlmError::BadResponse(
            "身份校验响应层级不是对象".to_string(),
        ));
    }
    let mut seen = false;
    let mut guest = false;
    let mut not_guest = false;
    for key in ["is_guest", "isGuest", "guest"] {
        match value.get(key) {
            None => {}
            Some(serde_json::Value::Bool(true)) => {
                seen = true;
                guest = true;
            }
            Some(serde_json::Value::Bool(false)) => {
                seen = true;
                not_guest = true;
            }
            // null 也是「字段存在但类型未知」：不得当作缺省跳过。
            Some(_) => {
                return Err(LlmError::BadResponse(
                    "身份校验响应的游客字段格式未知".to_string(),
                ));
            }
        }
    }
    if guest && not_guest {
        // 同一对象里互相矛盾的游客标志：结构未知，不能据此判定身份。
        return Err(LlmError::BadResponse(
            "身份校验响应的游客字段互相矛盾".to_string(),
        ));
    }
    Ok(if seen { Some(guest) } else { None })
}

/// 按端点声明的层级合并游客标记（A16）。
///
/// 规则：
/// 1. 每一层都先做类型检查（任何一层出现 `null`/非布尔 → `BadResponse`）；
/// 2. 层与层之间结论冲突（一处 true、另一处 false）→ `BadResponse`，不当游客也不当登录成功；
/// 3. 全部一致或缺失 → 返回合并结果。
pub(crate) fn merge_guest_flags(layers: &[(&str, &serde_json::Value)]) -> Result<Option<bool>> {
    let mut saw_true = false;
    let mut saw_false = false;
    for (label, value) in layers {
        match guest_flag(value)? {
            Some(true) => saw_true = true,
            Some(false) => saw_false = true,
            None => {}
        }
        let _ = label;
    }
    if saw_true && saw_false {
        return Err(LlmError::BadResponse(
            "身份校验响应的游客标记跨层级互相矛盾".to_string(),
        ));
    }
    Ok(if saw_true {
        Some(true)
    } else if saw_false {
        Some(false)
    } else {
        None
    })
}

async fn deepseek_verify_identity(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Option<VerifiedIdentity>> {
    let token = credential.require("token", "userToken")?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .get("https://chat.deepseek.com/api/v0/users/current")
        .headers(util::header_map(&[
            ("authorization", &format!("Bearer {token}")),
            ("accept", "*/*"),
            ("user-agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/132.0.0.0 Safari/537.36"),
        ]))
        .send_with_cancel(cancel)
        .await?;
    let status = response.status();
    if status.as_u16() == 401 {
        return Ok(None);
    }
    if !status.is_success() {
        // 5xx/限流等无法确认登录态：保留凭据（调用方只在 Err 时跳过清除）。
        return Err(LlmError::BadStatus {
            status: status.as_u16(),
            body: "upstream_error".to_string(),
        });
    }
    // R18-05/A16：身份校验用严格读取——分块错误/超限返回错误，不把截断前缀
    // 当完整响应解释（可能误判游客并条件清除凭据）。
    let body = super::sse::read_body_strict(response, "DeepSeek", 64 * 1024).await?;
    let value = serde_json::from_str::<serde_json::Value>(&body)
        .map_err(|_| LlmError::BadResponse("DeepSeek 身份校验响应不可解析".to_string()))?;
    deepseek_identity(&value)
}

fn deepseek_identity(value: &serde_json::Value) -> Result<Option<VerifiedIdentity>> {
    let code = value.get("code").and_then(|code| code.as_i64());
    match code {
        Some(0) => {
            // 200 + code=0 还必须带出可验证的账号字段（非游客）。
            let identity = value
                .get("data")
                .filter(|data| !data.is_null())
                .and_then(|data| data.get("biz_data").or(Some(data)))
                .filter(|identity| !identity.is_null());
            // 游客标志先于身份字段判定：游客也可能带 id（DeepSeek 会返回 guest id）。
            // 根 / data / biz_data / 身份对象逐层判，冲突或类型异常一律 BadResponse。
            // **显式 null 的层级也要送检**：跳过它等于把「结构未知」当成「没有字段」，
            // 一份 `data:null` 的响应会被误判成非游客并触发清凭据（A16 / R17 P0）。
            let mut layers: Vec<(&str, &serde_json::Value)> = vec![("root", value)];
            if let Some(data) = value.get("data") {
                layers.push(("data", data));
            }
            if let Some(biz) = value.get("data").and_then(|data| data.get("biz_data")) {
                layers.push(("biz_data", biz));
            }
            if let Some(identity) = identity.as_ref() {
                if !std::ptr::eq(*identity, value) {
                    layers.push(("identity", identity));
                }
            }
            if let Some(true) = merge_guest_flags(&layers)? {
                return Ok(None);
            }
            match identity {
                Some(identity) if has_account_identity(identity) => {
                    let user_id = verified_user_id(identity, &["user_id", "userId", "uid", "id"]);
                    if user_id.is_none() {
                        tracing::warn!(
                            root_keys = %util::response_key_summary(value),
                            identity_keys = %util::response_key_summary(identity),
                            "DeepSeek 身份校验通过但缺少稳定账号 ID"
                        );
                    }
                    Ok(Some(VerifiedIdentity { user_id }))
                }
                _ => Err(LlmError::BadResponse(format!(
                    "DeepSeek 身份校验响应缺少账号信息 {}",
                    util::response_key_summary(value)
                ))),
            }
        }
        // 任意非零业务码无法证明凭据失效（可能是风控/网关码）：保留凭据。
        Some(_) => Err(LlmError::BadResponse(
            "DeepSeek 身份校验返回未知业务码".to_string(),
        )),
        None => Err(LlmError::BadResponse(
            "DeepSeek 身份校验响应缺少 code".to_string(),
        )),
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deepseek_extracts_stable_id_from_verified_profile_only() {
        let profile = json!({"code": 0, "data": {"biz_data": {"id": 42, "is_guest": false}}});
        let identity = deepseek_identity(&profile).unwrap().unwrap();
        assert_eq!(identity.user_id.as_deref(), Some("42"));

        let profile = json!({"code": 0, "data": {"email": "person@example.com", "id": "0"}});
        assert!(deepseek_identity(&profile)
            .unwrap()
            .unwrap()
            .user_id
            .is_none());

        let guest = json!({"code": 0, "data": {"id": 42, "is_guest": true}});
        assert!(deepseek_identity(&guest).unwrap().is_none());
    }
}
