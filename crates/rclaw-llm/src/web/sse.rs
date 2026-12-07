//! 网页模型适配器共用的 HTTP/SSE/NDJSON 读取与错误归类。
//!
//! 关键约束（设计稿 §15.6 / §16.6 / §17.5）：
//! - **按字节缓冲到完整行**再解码，跨 chunk 的中文字符不会被 lossy 损坏；
//! - 明确区分「协议终止」「自然 EOF」「帧截断」；缺终止语义的 EOF 由适配器映射成
//!   `StreamAborted`，不能当成成功；
//! - 行/事件/总字节/事件数都有硬上限；
//! - 上游错误正文**不进入** `LlmError`：只提取白名单安全错误码。

use futures::StreamExt;

use crate::error::{LlmError, Result};
use crate::web::WebErrorKind;

/// SSE 解析限额。
#[derive(Debug, Clone, Copy)]
pub struct SseLimits {
    pub max_line_bytes: usize,
    pub max_event_bytes: usize,
    pub max_total_bytes: usize,
    pub max_events: usize,
}

impl Default for SseLimits {
    fn default() -> Self {
        SseLimits {
            max_line_bytes: 1024 * 1024,
            max_event_bytes: 4 * 1024 * 1024,
            max_total_bytes: 32 * 1024 * 1024,
            max_events: 10_000,
        }
    }
}

/// 一条完整 SSE 事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

/// 读取循环的控制信号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Continue,
    Stop,
}

/// 读取结束方式（供适配器归约成功/失败）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadOutcome {
    /// 收到协议终止（`[DONE]`、适配器声明的终止事件、或 on_event 返回 Stop）。
    Completed,
    /// 自然 EOF：没有协议终止标记；是否算成功由适配器决定。
    Eof,
}

// ---------------------------------------------------------------------------
// SSE 解码器（纯状态机，便于用字节切片做切分测试）
// ---------------------------------------------------------------------------

pub struct SseDecoder {
    limits: SseLimits,
    buffer: Vec<u8>,
    event: String,
    data: Vec<String>,
    data_bytes: usize,
    total_bytes: usize,
    events: usize,
}

impl SseDecoder {
    pub fn new(limits: SseLimits) -> Self {
        SseDecoder {
            limits,
            buffer: Vec::new(),
            event: String::new(),
            data: Vec::new(),
            data_bytes: 0,
            total_bytes: 0,
            events: 0,
        }
    }

    /// 喂入一个任意边界的字节块，返回本次完整解析出的事件。
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>> {
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
        if self.total_bytes > self.limits.max_total_bytes {
            return Err(LlmError::BadResponse(format!(
                "SSE 超过总字节上限 {}",
                self.limits.max_total_bytes
            )));
        }
        self.buffer.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let mut line = self.buffer.drain(..=pos).collect::<Vec<u8>>();
            line.pop(); // '\n'
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if let Some(event) = self.process_line(&line)? {
                out.push(event);
            }
        }
        if self.buffer.len() > self.limits.max_line_bytes {
            return Err(LlmError::BadResponse(format!(
                "SSE 单行超过 {} 字节",
                self.limits.max_line_bytes
            )));
        }
        Ok(out)
    }

    /// 流结束：`allow_eof_final` 为 true 时允许无换行分隔的完整尾事件/尾行。
    pub fn finish(&mut self, allow_eof_final: bool) -> Result<Vec<SseEvent>> {
        let mut out = Vec::new();
        if !self.buffer.is_empty() {
            if !allow_eof_final {
                return Err(LlmError::StreamAborted(
                    "SSE 在未完成的行中途结束".to_string(),
                ));
            }
            let line = std::mem::take(&mut self.buffer);
            if let Some(event) = self.process_line(&line)? {
                out.push(event);
            }
        }
        if !self.data.is_empty() {
            if !allow_eof_final {
                return Err(LlmError::StreamAborted(
                    "SSE 在事件未以空行结束时断开".to_string(),
                ));
            }
            out.push(self.dispatch()?);
        }
        Ok(out)
    }

    fn process_line(&mut self, line: &[u8]) -> Result<Option<SseEvent>> {
        let line = std::str::from_utf8(line)
            .map_err(|_| LlmError::BadResponse("SSE 行不是合法 UTF-8".to_string()))?;
        if line.is_empty() {
            if self.data.is_empty() {
                self.event.clear();
                return Ok(None);
            }
            return Ok(Some(self.dispatch()?));
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest).to_string();
            self.data_bytes = self.data_bytes.saturating_add(value.len());
            if self.data_bytes > self.limits.max_event_bytes {
                return Err(LlmError::BadResponse(format!(
                    "SSE 单事件超过 {} 字节",
                    self.limits.max_event_bytes
                )));
            }
            self.data.push(value);
        } else if let Some(rest) = line.strip_prefix("event:") {
            self.event = rest.trim().to_string();
        }
        // 注释（:）、id、retry 忽略。
        Ok(None)
    }

    fn dispatch(&mut self) -> Result<SseEvent> {
        self.events = self.events.saturating_add(1);
        if self.events > self.limits.max_events {
            return Err(LlmError::BadResponse(format!(
                "SSE 事件数超过 {}",
                self.limits.max_events
            )));
        }
        let data = std::mem::take(&mut self.data).join("\n");
        self.data_bytes = 0;
        let event = std::mem::take(&mut self.event);
        Ok(SseEvent { event, data })
    }
}

/// 逐事件读取 SSE。
///
/// `allow_eof_final` 只对「该厂商协议允许以完整尾事件结束」的适配器传 true；
/// 其余情况下的 EOF 返回 `Eof`，由适配器判定是否 `StreamAborted`。
pub async fn read_sse(
    response: reqwest::Response,
    limits: SseLimits,
    allow_eof_final: bool,
    on_event: impl FnMut(&SseEvent) -> Result<Control>,
) -> Result<ReadOutcome> {
    read_sse_with(response, limits, allow_eof_final, true, on_event).await
}

/// 同 [`read_sse`]，但可让适配器自己消费 `[DONE]`（需要“先成功终态、再归约
/// 业务失败/长度”的厂商用 `intercept_done=false`）。
pub async fn read_sse_with(
    response: reqwest::Response,
    limits: SseLimits,
    allow_eof_final: bool,
    intercept_done: bool,
    mut on_event: impl FnMut(&SseEvent) -> Result<Control>,
) -> Result<ReadOutcome> {
    let mut stream = response.bytes_stream();
    let mut decoder = SseDecoder::new(limits);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| crate::error::transport_error(&error))?;
        for event in decoder.push(&chunk)? {
            if intercept_done && event.data.trim() == "[DONE]" {
                return Ok(ReadOutcome::Completed);
            }
            if on_event(&event)? == Control::Stop {
                return Ok(ReadOutcome::Completed);
            }
        }
    }
    for event in decoder.finish(allow_eof_final)? {
        if intercept_done && event.data.trim() == "[DONE]" {
            return Ok(ReadOutcome::Completed);
        }
        if on_event(&event)? == Control::Stop {
            return Ok(ReadOutcome::Completed);
        }
    }
    Ok(ReadOutcome::Eof)
}

// ---------------------------------------------------------------------------
// NDJSON
// ---------------------------------------------------------------------------

pub struct NdjsonDecoder {
    limits: SseLimits,
    buffer: Vec<u8>,
    total_bytes: usize,
    records: usize,
}

impl NdjsonDecoder {
    pub fn new(limits: SseLimits) -> Self {
        NdjsonDecoder {
            limits,
            buffer: Vec::new(),
            total_bytes: 0,
            records: 0,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<String>> {
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
        if self.total_bytes > self.limits.max_total_bytes {
            return Err(LlmError::BadResponse(format!(
                "NDJSON 超过总字节上限 {}",
                self.limits.max_total_bytes
            )));
        }
        self.buffer.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let mut line = self.buffer.drain(..=pos).collect::<Vec<u8>>();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if let Some(record) = self.record(&line)? {
                out.push(record);
            }
        }
        if self.buffer.len() > self.limits.max_line_bytes {
            return Err(LlmError::BadResponse(format!(
                "NDJSON 单行超过 {} 字节",
                self.limits.max_line_bytes
            )));
        }
        Ok(out)
    }

    pub fn finish(&mut self, allow_eof_record: bool) -> Result<Vec<String>> {
        if self.buffer.is_empty() {
            return Ok(Vec::new());
        }
        if !allow_eof_record {
            return Err(LlmError::StreamAborted(
                "NDJSON 在未完成的行中途结束".to_string(),
            ));
        }
        let line = std::mem::take(&mut self.buffer);
        Ok(self.record(&line)?.into_iter().collect::<Vec<_>>())
    }

    fn record(&mut self, line: &[u8]) -> Result<Option<String>> {
        let text = std::str::from_utf8(line)
            .map_err(|_| LlmError::BadResponse("NDJSON 行不是合法 UTF-8".to_string()))?;
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        self.records = self.records.saturating_add(1);
        if self.records > self.limits.max_events {
            return Err(LlmError::BadResponse(format!(
                "NDJSON 记录数超过 {}",
                self.limits.max_events
            )));
        }
        Ok(Some(text.to_string()))
    }
}

pub async fn read_ndjson(
    response: reqwest::Response,
    limits: SseLimits,
    allow_eof_record: bool,
    mut on_record: impl FnMut(&str) -> Result<Control>,
) -> Result<ReadOutcome> {
    let mut stream = response.bytes_stream();
    let mut decoder = NdjsonDecoder::new(limits);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| crate::error::transport_error(&error))?;
        for record in decoder.push(&chunk)? {
            if on_record(&record)? == Control::Stop {
                return Ok(ReadOutcome::Completed);
            }
        }
    }
    for record in decoder.finish(allow_eof_record)? {
        if on_record(&record)? == Control::Stop {
            return Ok(ReadOutcome::Completed);
        }
    }
    Ok(ReadOutcome::Eof)
}

// ---------------------------------------------------------------------------
// 状态码 / 错误归类
// ---------------------------------------------------------------------------

/// 错误正文读取上限（只用于提取安全错误码，不进入错误链）。
pub const MAX_ERROR_BODY: usize = 4 * 1024;

/// 非 2xx 响应 → 本地固定类别（[`ensure_success`] 与 JSON 端点共用）。
///
/// §14.2/§16.2/§17.6：上游正文/错误码永不进入错误链与 UI；错误码只用于归类
/// （[`super::vendors::util::classify_code`] 的已知模式），归类不了也只报状态码。
pub(crate) async fn error_status(response: reqwest::Response, vendor: &str) -> LlmError {
    let code = response.status().as_u16();
    let body = read_capped_body(response, MAX_ERROR_BODY).await;
    // r4-P0：归类用原文候选（未知值参与分类不透出），显示用码表门槛。
    let classified = classify_error_candidates(&body);
    let web = |kind: WebErrorKind, message: String| LlmError::Web { kind, message };
    match code {
        401 => web(
            WebErrorKind::AuthExpired,
            format!("{vendor} 登录已失效，请重新登录"),
        ),
        403 => {
            // 403 也带业务码 detail（白名单 code=）：r29 真机「无权使用该模型」
            // 背后的服务端业务码被固定文案吞掉，排障多绕一圈（r2-R-K）。
            let detail = safe_error_code(&body)
                .map(|code| format!("，code={code}"))
                .unwrap_or_default();
            match classified {
                Some(WebErrorKind::Captcha) => web(
                    WebErrorKind::Captcha,
                    format!("{vendor} 要求人机验证，请完成验证后重试"),
                ),
                _ => web(
                    WebErrorKind::Forbidden,
                    format!("{vendor} 拒绝访问（登录态或账号权限不足{detail}）"),
                ),
            }
        }
        429 => web(
            WebErrorKind::RateLimited,
            format!("{vendor} 免费额度/速率受限（429）"),
        ),
        _ => {
            // 厂商自家错误码进文案（白名单键提取，固定命名空间非上游原文）：
            // 清言旧会话 400 这类「形状/超限」问题没有它无法定位。
            let detail = safe_error_code(&body)
                .map(|code| format!("，code={code}"))
                .unwrap_or_default();
            match classified {
                Some(kind) => web(kind, format!("{vendor} 请求失败（HTTP {code}{detail}）")),
                None => web(
                    WebErrorKind::ProtocolAborted,
                    format!("{vendor} 请求失败（HTTP {code}{detail}）"),
                ),
            }
        }
    }
}

/// 检查响应状态；非 2xx 时**只输出本地固定类别**。
pub async fn ensure_success(
    response: reqwest::Response,
    vendor: &str,
) -> Result<reqwest::Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    Err(error_status(response, vendor).await)
}

/// 读取响应体（带上限），用于非流式接口。
/// 身份校验用的**严格**有界读取（R18-05/A16）：分块错误、超限都返回错误，
/// 不再静默截断——截断后的「可解析前缀」可能被当成完整游客响应而误清凭据。
pub async fn read_body_strict(
    mut response: reqwest::Response,
    label: &str,
    limit: usize,
) -> Result<String> {
    let mut out: Vec<u8> = Vec::new();
    loop {
        let Some(chunk) = response.chunk().await.transpose() else {
            break;
        };
        let chunk = chunk.map_err(|error| crate::error::transport_error(&error))?;
        if out.len() + chunk.len() > limit {
            return Err(LlmError::BadResponse(format!(
                "{label} 响应读取超过 {limit} 字节上限（读取不完整，按失败处理）"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    String::from_utf8(out).map_err(|_| LlmError::BadResponse(format!("{label} 响应不是有效 UTF-8")))
}

pub async fn read_capped_body(mut response: reqwest::Response, limit: usize) -> String {
    let mut out: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.transpose() {
        let Ok(chunk) = chunk else { break };
        let remaining = limit.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 上游 JSON 正文里的错误码候选（**原文**）：顶层 `code`/`error_code`/
/// `error_type`/`biz_code`/`status` 与嵌套 `error`/`data` 的同名键，按序收集。
/// 原文只用于本地归类；显示出口另经
/// [`crate::web::vendors::util::KNOWN_VENDOR_CODES`] 码表门槛。
fn error_code_candidates(body: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let mut candidates: Vec<&serde_json::Value> = Vec::new();
    for key in ["code", "error_code", "error_type", "biz_code", "status"] {
        if let Some(value) = value.get(key) {
            candidates.push(value);
        }
    }
    for path in ["error", "data"] {
        if let Some(nested) = value.get(path) {
            for key in ["code", "error_code", "error_type", "biz_code"] {
                if let Some(value) = nested.get(key) {
                    candidates.push(value);
                }
            }
        }
    }
    candidates
        .iter()
        .filter_map(|candidate| match candidate {
            serde_json::Value::String(text) => Some(text.clone()),
            serde_json::Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
        .collect()
}

/// 从上游 JSON 正文里提取**可显示**的错误码；提取不到返回 None。
///
/// r4-P0：与非 2xx 链路同治——只放行 [`KNOWN_VENDOR_CODES`] 码表内的完整
/// 码值；任意未知码值（号码/令牌/验证码形状）不进入错误链与 UI。
fn safe_error_code(body: &str) -> Option<String> {
    use crate::web::vendors::util::KNOWN_VENDOR_CODES;
    error_code_candidates(body)
        .into_iter()
        .find(|text| KNOWN_VENDOR_CODES.contains(&text.as_str()))
}

/// 归类出口：用**原文**候选依次做关键字归类（未知值参与分类但不透出）。
fn classify_error_candidates(body: &str) -> Option<WebErrorKind> {
    error_code_candidates(body)
        .iter()
        .find_map(|text| crate::web::vendors::util::classify_code(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(chunks: &[&[u8]], allow_eof_final: bool) -> Result<Vec<SseEvent>> {
        let mut decoder = SseDecoder::new(SseLimits::default());
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend(decoder.push(chunk)?);
        }
        out.extend(decoder.finish(allow_eof_final)?);
        Ok(out)
    }

    #[test]
    fn chinese_split_at_every_byte_boundary() {
        // "你好" 的 UTF-8 字节逐字节喂入，跨 chunk 不能损坏。
        let payload = "data: 你好\n\n".as_bytes();
        for split in 0..=payload.len() {
            let events = collect(&[&payload[..split], &payload[split..]], true).unwrap();
            assert_eq!(events.len(), 1, "split={split}");
            assert_eq!(events[0].data, "你好", "split={split}");
        }
    }

    #[test]
    fn crlf_and_multiline_data() {
        let events = collect(&[b"event: x\r\ndata: a\r\ndata: b\r\n\r\n"], true).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "x");
        assert_eq!(events[0].data, "a\nb");
    }

    #[test]
    fn eof_without_blank_line_is_rejected_unless_allowed() {
        assert!(collect(&[b"data: hello\n"], false).is_err());
        let events = collect(&[b"data: hello\n"], true).unwrap();
        assert_eq!(events[0].data, "hello");
    }

    #[test]
    fn truncated_line_is_rejected() {
        assert!(collect(&[b"data: par"], false).is_err());
        assert!(collect(&[b"data: par"], true).is_ok());
    }

    #[test]
    fn line_limit_is_enforced() {
        let limits = SseLimits {
            max_line_bytes: 8,
            ..SseLimits::default()
        };
        let mut decoder = SseDecoder::new(limits);
        assert!(decoder.push(b"data: 123456789").is_err());
    }

    #[test]
    fn safe_error_code_extracts_whitelisted_values() {
        assert_eq!(
            safe_error_code(r#"{"code":"FRONTEND_CAPTCHA_REQUIRED"}"#),
            Some("FRONTEND_CAPTCHA_REQUIRED".to_string())
        );
        assert_eq!(
            safe_error_code(r#"{"data":{"biz_code":40003}}"#),
            Some("40003".to_string())
        );
        assert_eq!(safe_error_code("<html>secret</html>"), None);
        // r4-P0：未知码值（含验证码形状的短数字）不进显示出口——只用于归类。
        assert_eq!(safe_error_code(r#"{"code":"SOME_UNKNOWN_CODE"}"#), None);
        assert_eq!(safe_error_code(r#"{"code":4321}"#), None);
        // 已知码值照常显示；未知值仍能参与关键字归类。
        assert_eq!(
            classify_error_candidates(r#"{"code":"permission denied"}"#),
            Some(WebErrorKind::Forbidden)
        );
        assert_eq!(
            classify_error_candidates(r#"{"code":"SOME_UNKNOWN_CODE"}"#),
            None
        );
    }

    #[test]
    fn ndjson_split_and_eof() {
        let mut decoder = NdjsonDecoder::new(SseLimits::default());
        let mut out = decoder.push(b"{\"a\":1}\n{\"b\":").unwrap();
        out.extend(decoder.push(b"2}\n").unwrap());
        assert_eq!(out, vec!["{\"a\":1}", "{\"b\":2}"]);
        assert!(decoder.finish(false).is_ok());
    }
}
