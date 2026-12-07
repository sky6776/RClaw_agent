//! CDP 浏览器共享内核：协议层 + 传输抽象 + 工具面（桌面 / 安卓共用）。
//!
//! 传输两实现（[`DevtoolsTransport`]）：
//! - 桌面 [`HeadlessChromiumTransport`]：拉起本机 Chrome/Edge 无头实例
//!   （`--headless --remote-debugging-port=0`），经 TCP DevTools 端口驱动——
//!   与 Playwright 的 cdp 后端同源机制，但不需要 Node 运行时；
//! - 安卓（rclaw-android::cdp_browser::AndroidTransport）：长驻调试 WebView，
//!   经 abstract unix socket 直连。
//!
//! Google 拒绝的根因治理 + 拟人化（反爬优先策略）：
//! - 会话建立：UA 清洗覆写（桌面去 `HeadlessChrome`、安卓去 WebView `; wv`，
//!   带一致性 Client Hints 元数据）；`Emulation.setFocusEmulationEnabled` +
//!   stealth 注入（`navigator.webdriver` 掩蔽、`document.hasFocus()` 前台化、
//!   `window.chrome` shim、PDF Viewer 三件套 plugins/mimeTypes——均为真机
//!   bot.sannysoft 实测暴露项；WebGL 渲染器实测已是真 GPU【Adreno 616，
//!   离屏 + LAYER_TYPE_SOFTWARE 不影响 WebGL 的 GL 上下文】，不做 hook，
//!   canvas 噪声/字体/AudioContext 指纹破坏正常页面或性价比低，明确不做）；
//! - `Fetch` 拦截摘掉 WebView 网络栈强加的 `X-Requested-With`（应用包名指纹）；
//! - 交互事件词汇随 UA 与挂载态分流（真机 vivo WebView83 实测）：移动端
//!   attached（面板展开）用 `Input.synthesize*` 合成手势（tap/scroll，真实
//!   手势管线 → trusted 输入）；离屏（面板收起、合成器不活跃）一切注入事件
//!   ack 照常但滚动/点击零效果——滚动/点击改走页内 JS（scrollBy / click，
//!   isTrusted=false），输入的 insertText/键盘通路不受影响；桌面保持鼠标/
//!   滚轮。`Input.dispatchTouchEvent` 在本机 attached/离屏都不可靠（拖拽链
//!   动辄秒级 ack 甚至超时），已弃用；鼠标滚轮在手机上不作为回退（非人形
//!   输入且离屏无效）；
//! - Cookie 由真实网络栈跨调用保持（Java 侧 teardown 时 `CookieManager.flush`
//!   落盘，进程被杀不丢已养的风控信誉）。
//!
//! Google 风控页（CAPTCHA）park/long-poll：browser_navigate 命中风控页时本次
//! 调用不返回——外呼 transport 通知用户（安卓：高优通知 + 悬浮窗展开人工过码；
//! 桌面：无外呼），然后 select 三臂等待：1.5s 轮询页面恢复（用户过完码 Google
//! 自动跳回，无需 Java→Rust 信号）/ 180s 超时标注返回 / 连接断开（悬浮窗「关闭
//! 会话」）报取消。恢复后重新提取，agent 同回合无缝继续。
//!
//! 检索不设专用工具：模型直接 navigate 到任意搜索引擎的结果页 URL
//! （EXTRACT_JS 按主机名解析 SERP 并过滤广告），引擎自由选择。
//!
//! 截图：安卓按悬浮窗挂载状态分流——attached 有真实合成器帧走
//! `Page.captureScreenshot`，离屏走 `View.draw` 软件位图（CDP 截图空白）；
//! 桌面无头实例直接 CDP 截图。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch, Mutex as AsyncMutex};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::{Tool, ToolResult};

/// open 动作返回正文的字符上限（保上下文预算）。
const PAGE_TEXT_MAX_CHARS: usize = 6_000;
/// 报告行里页面标题 / URL 的字符上限：二者直接来自页面（document.title / location.href），
/// 恶意或失控页面能塞进数 MB，不截断会把工具结果连同后续整段对话上下文一起撑爆。
const PAGE_TITLE_MAX_CHARS: usize = 300;
const PAGE_URL_MAX_CHARS: usize = 2_000;
/// 单条 CDP WebSocket 消息的字节上限（见 `ws_over`）。
const CDP_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// 页面提取结果（提取 JS 的返回契约：字段一一对应）。
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct PagePayload {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub results: Vec<SearchEntry>,
    /// 风控/同意页标注（提取 JS 填写；页面正常时为空串）。
    #[serde(default)]
    pub blocked: String,
    /// park 过码等待的结果说明（Rust 侧填写；非提取 JS 产出，未 park 为空）。
    #[serde(default)]
    pub park_note: String,
}

/// SERP 单条结果（提取 JS 解析并过滤广告后产出）。
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct SearchEntry {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub snippet: String,
}

/// 单行化：进度/结果行不允许内嵌换行破坏格式。
fn single_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// 单行标签（标题 / URL）的截断：单行化后按字符截断，超长以省略号收尾。
fn clip_label(text: &str, max_chars: usize) -> String {
    let line = single_line(text);
    if line.chars().count() <= max_chars {
        return line;
    }
    let mut clipped: String = line.chars().take(max_chars).collect();
    clipped.push_str("…（已截断）");
    clipped
}

/// 按字符截断（CJK 安全），超长补省略说明。
fn truncate_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push_str(&format!(
        "\n\n（正文共 {count} 字符，已截断至 {max_chars}）"
    ));
    truncated
}

/// 装箱后的 DevTools 原始流（unix socket / tcp 统一形态；WS 握手前交给
/// 协议层，避免 WebSocketStream 的类型参数分裂）。
/// AsyncRead + AsyncWrite + Unpin + Send 的合并（trait object 只允许一个
/// 非 auto trait，聚合后再 Box）。
pub trait RawDuplex: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> RawDuplex for T {}

pub type RawStream = Box<dyn RawDuplex>;

/// 握手完成后的 CDP 连接。
pub type Ws = WebSocketStream<RawStream>;

/// `/json/list` 探测请求（Connection: close，一发一收读到 EOF）。
const HTTP_JSON_LIST: &[u8] =
    b"GET /json/list HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";

pub const LOGIN_PAGE_UNAVAILABLE: &str = "登录窗口已关闭或浏览器已退出，请重新打开登录窗口";

/// `/json/list` 应答里挑 page target。调试开关会暴露同进程的其它 WebView
/// （安卓的 Tauri 主界面 / 桌面的扩展页）：按 URL 排除应用界面
/// （tauri/file/data/devtools），优先 about:blank（会话初始态）。
fn pick_page_target(body: &str) -> Result<String, String> {
    let targets: Vec<Value> =
        serde_json::from_str(body).map_err(|e| format!("解析 /json/list 失败: {e}"))?;
    let mut fallback: Option<String> = None;
    for target in &targets {
        if target.get("type").and_then(Value::as_str) != Some("page") {
            continue;
        }
        let url = target.get("url").and_then(Value::as_str).unwrap_or("");
        let is_app_ui = url.starts_with("tauri://")
            || url.starts_with("http://tauri.localhost")
            || url.starts_with("https://tauri.localhost")
            || url.starts_with("file://")
            || url.starts_with("data:")
            || url.starts_with("devtools://")
            || url.starts_with("about:tauri");
        if is_app_ui {
            continue;
        }
        if url == "about:blank" {
            return target
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| "page target 缺少 id".to_string());
        }
        if fallback.is_none() {
            fallback = target.get("id").and_then(Value::as_str).map(str::to_string);
        }
    }
    fallback.ok_or_else(|| "DevTools 没有可用的 page target（应用界面除外）".to_string())
}

/// 对已连上的 DevTools 流做 `/json/list` 探测，返回 page target id。
/// 实测 Chromium 的 DevTools HTTP 服务是 keep-alive（`Connection: close`
/// 也不断开），不能等 EOF——按 Content-Length 读满即认为应答完成。
pub async fn probe_page_target<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    stream: &mut S,
) -> Result<String, String> {
    let body = devtools_http_body(stream, HTTP_JSON_LIST).await?;
    pick_page_target(&body)
}

async fn devtools_http_body<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    stream: &mut S,
    request: &[u8],
) -> Result<String, String> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    stream
        .write_all(request)
        .await
        .map_err(|e| format!("探测请求失败: {e}"))?;
    let mut buf: Vec<u8> = Vec::new();
    let read_all = async {
        let mut chunk = [0u8; 8192];
        loop {
            if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let content_length = String::from_utf8_lossy(&buf[..at])
                    .split('\n')
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, value)| value.trim().parse::<usize>().ok());
                match content_length {
                    Some(len) if at + 4 + len <= buf.len() => return Ok(()),
                    Some(_) => {}          // 响应体未读满，继续收
                    None => return Ok(()), // 无长度声明：读到哪算哪（服务关流即完）
                }
            }
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    };
    tokio::time::timeout(Duration::from_secs(5), read_all)
        .await
        .map_err(|_| "探测超时".to_string())?
        .map_err(|e: std::io::Error| format!("探测读取失败: {e}"))?;
    let text = String::from_utf8_lossy(&buf);
    let (headers, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| "DevTools HTTP 应答缺少响应体".to_string())?;
    if headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        != Some("200")
    {
        return Err("DevTools HTTP 探测未成功".to_string());
    }
    Ok(body.to_string())
}

/// 在原始流上做 WebSocket 握手，连到指定 page target。
async fn ws_over(stream: RawStream, target: &str) -> Result<Ws, String> {
    ws_over_path(stream, &format!("/devtools/page/{target}")).await
}

async fn ws_over_path(stream: RawStream, path: &str) -> Result<Ws, String> {
    let request: tokio_tungstenite::tungstenite::handshake::client::Request =
        format!("ws://localhost{path}")
            .into_client_request()
            .map_err(|e| format!("构造 CDP WebSocket 请求失败: {e}"))?;
    // 单条 CDP 应答的大小上限：tungstenite 默认允许 64 MiB 的消息，一条超长应答（页面脚本
    // 返回巨量文本 / 超大截图）就要整块缓冲在内存里，APK 上足以被 OOM 杀掉。截图 PNG 的
    // base64 通常在个位数 MiB，16 MiB 足够；超限由 tungstenite 判错断连，走正常重连。
    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
        max_message_size: Some(CDP_MAX_MESSAGE_BYTES),
        max_frame_size: Some(CDP_MAX_MESSAGE_BYTES),
        ..Default::default()
    };
    // 握手无响应（内核卡死）不能无限等。
    let (ws, response) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::client_async_with_config(request, stream, Some(config)),
    )
    .await
    .map_err(|_| "CDP WebSocket 握手超时".to_string())?
    .map_err(|e| format!("CDP WebSocket 握手失败: {e}"))?;
    tracing::debug!(status = %response.status(), "CDP WebSocket 已握手");
    Ok(ws)
}

fn devtools_path_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn browser_ws_path(body: &str, port: u16) -> Result<String, String> {
    let value: Value =
        serde_json::from_str(body).map_err(|_| "登录浏览器的 DevTools 版本响应无效".to_string())?;
    let url = value
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .and_then(|url| reqwest::Url::parse(url).ok())
        .filter(|url| {
            url.scheme() == "ws"
                && url.host_str() == Some("127.0.0.1")
                && url.port() == Some(port)
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        })
        .ok_or_else(|| "登录浏览器的 DevTools WebSocket 不是本实例端点".to_string())?;
    if !url
        .path()
        .strip_prefix("/devtools/browser/")
        .is_some_and(devtools_path_segment)
    {
        return Err("登录浏览器缺少有效的浏览器级 DevTools 路径".to_string());
    }
    Ok(url.path().to_string())
}

// ---------------------------------------------------------------------------
// CDP 协议：manager 任务（串行命令 + 事件处理）
// ---------------------------------------------------------------------------

/// 一条待发送的 CDP 命令；应答经 oneshot 回给调用方（调用方自带超时）。
struct CdpCommand {
    method: String,
    params: Value,
    resp: oneshot::Sender<Result<Value, String>>,
}

/// 会话句柄：clone 共用同一条连接（pub 因传输 trait 的截图方法需要它；
/// 字段私有，外部只能透传）。
#[derive(Clone)]
pub struct Session {
    tx: mpsc::Sender<CdpCommand>,
    load_rx: watch::Receiver<u64>,
}

impl Session {
    async fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .clone()
            .send(CdpCommand {
                method: method.to_string(),
                params,
                resp: resp_tx,
            })
            .await
            .map_err(|_| "CDP 连接已断开".to_string())?;
        let reply = tokio::time::timeout(timeout, resp_rx)
            .await
            .map_err(|_| format!("CDP 命令 {method} 超时"))?
            .map_err(|_| "CDP 连接已断开".to_string())??;
        Ok(reply)
    }

    /// 等待一次新的页面加载完成（`Page.loadEventFired` 计数超过 `after`）。
    async fn wait_load(&self, after: u64, timeout: Duration) -> Result<(), String> {
        let mut rx = self.load_rx.clone();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if *rx.borrow_and_update() > after {
                return Ok(());
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err("页面加载超时".to_string());
            }
            match tokio::time::timeout(deadline - now, rx.changed()).await {
                Err(_) => return Err("页面加载超时".to_string()),
                Ok(Err(_)) => return Err("CDP 连接已断开".to_string()),
                Ok(Ok(())) => {
                    if *rx.borrow_and_update() > after {
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Fetch.interception 的改写：摘掉 WebView 网络栈强加的 `X-Requested-With`
/// （应用包名指纹），其余头原样保留。入参是 paused 事件里 request.headers 的
/// object map。
fn strip_x_requested_with(headers: &Value) -> Value {
    let mut map = headers.as_object().cloned().unwrap_or_default();
    let doomed: Vec<String> = map
        .keys()
        .filter(|k| k.eq_ignore_ascii_case("X-Requested-With"))
        .cloned()
        .collect();
    for key in doomed {
        map.remove(&key);
    }
    Value::Object(map)
}

/// 把改写后的 object map 变成 Fetch.continueRequest 的 `headers` 数组形态
/// （CDP ≥ 126；旧版 WebView 收 object，两种形态按序降级，见 run_connection）。
fn header_entries(headers: &Value) -> Value {
    Value::Array(
        headers
            .as_object()
            .map(|map| {
                map.iter()
                    .map(|(name, value)| {
                        json!({ "name": name, "value": value.as_str().unwrap_or_default() })
                    })
                    .collect()
            })
            .unwrap_or_default(),
    )
}

/// 某条放行命令失败后的降级队列：requestId + 剩余尝试。
struct FetchRetry {
    request_id: String,
    attempts: std::vec::IntoIter<Value>,
}

/// manager：持有 WebSocket 写半边，串行发命令、按 id 回应答、处理事件。
/// `Page.loadEventFired` 驱动 load 计数（wait_load 等它）；Fetch 拦截的
/// 放行命令失败时按 attempts 降级，最终以无头放行兜底——宁可带上指纹也不让
/// 页面卡死在拦截器里。
async fn run_connection(ws: Ws, mut rx: mpsc::Receiver<CdpCommand>, load_tx: watch::Sender<u64>) {
    let (mut sink, mut stream) = ws.split();
    let mut next_id: u64 = 0;
    let mut pending: HashMap<u64, oneshot::Sender<Result<Value, String>>> = HashMap::new();
    let mut fetch_retry: HashMap<u64, FetchRetry> = HashMap::new();
    loop {
        enum Item {
            Msg(Message),
            Cmd(CdpCommand),
        }
        let item = tokio::select! {
            msg = stream.next() => match msg {
                Some(Ok(message)) => Item::Msg(message),
                Some(Err(error)) => {
                    tracing::warn!("CDP WebSocket 读错误: {error}");
                    break;
                }
                None => break,
            },
            cmd = rx.recv() => match cmd {
                Some(cmd) => Item::Cmd(cmd),
                None => break,
            },
        };
        match item {
            Item::Cmd(cmd) => {
                next_id += 1;
                let id = next_id;
                pending.insert(id, cmd.resp);
                let frame = json!({ "id": id, "method": cmd.method, "params": cmd.params });
                if let Err(error) = sink.send(Message::Text(frame.to_string())).await {
                    tracing::warn!("CDP WebSocket 写失败: {error}");
                    break;
                }
            }
            Item::Msg(Message::Text(text)) => {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(id) = value.get("id").and_then(Value::as_u64) {
                    let resp = pending.remove(&id);
                    let failed = value.get("error").is_some();
                    // 放行应答（无论成败）都先清跟踪记录——成功即完事；失败按
                    // 剩余形态降级：数组形态 → object 形态 → 原样放行兜底
                    // （兜底本身不再跟踪，它是终态）。
                    if let Some(FetchRetry {
                        request_id,
                        mut attempts,
                    }) = fetch_retry.remove(&id)
                    {
                        if failed {
                            if let Some(params) = attempts.next() {
                                send_fire_and_forget(
                                    &mut sink,
                                    &mut next_id,
                                    &mut fetch_retry,
                                    &request_id,
                                    attempts,
                                    params,
                                )
                                .await;
                                continue;
                            }
                            next_id += 1;
                            let frame = json!({
                                "id": next_id,
                                "method": "Fetch.continueRequest",
                                "params": { "requestId": request_id },
                            });
                            if let Err(error) = sink.send(Message::Text(frame.to_string())).await {
                                tracing::warn!("CDP WebSocket 写失败（放行兜底）: {error}");
                                break;
                            }
                            continue;
                        }
                        // 放行成功：记录已清，无事可做。
                        continue;
                    }
                    if let Some(resp) = resp {
                        let result = match value.get("error") {
                            Some(error) => Err(format!(
                                "CDP 错误: {}",
                                error
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("未知")
                            )),
                            None => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let _ = resp.send(result);
                    }
                    continue;
                }
                match value.get("method").and_then(Value::as_str).unwrap_or("") {
                    "Fetch.requestPaused" => {
                        handle_fetch_paused(&mut sink, &mut next_id, &mut fetch_retry, &value)
                            .await;
                    }
                    "Page.loadEventFired" => {
                        load_tx.send_modify(|count| *count += 1);
                    }
                    "Page.javascriptDialogOpening" => {
                        // alert/confirm/prompt/beforeunload 弹窗会阻塞渲染进程的 JS 线程：
                        // 不处置则此后所有 Runtime.evaluate / 导航统统超时，会话永久卡死。
                        // 无人值守只能自动处置：beforeunload 放行（导航 / 关闭得以继续），
                        // 其余一律关闭（不替用户确认任何动作）。
                        let kind = value
                            .pointer("/params/type")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let accept = kind == "beforeunload";
                        next_id += 1;
                        let frame = json!({
                            "id": next_id,
                            "method": "Page.handleJavaScriptDialog",
                            "params": { "accept": accept },
                        });
                        if let Err(error) = sink.send(Message::Text(frame.to_string())).await {
                            tracing::warn!("CDP WebSocket 写失败（关闭页面弹窗）: {error}");
                            break;
                        }
                    }
                    _ => {}
                }
            }
            Item::Msg(Message::Ping(payload)) => {
                let _ = sink.send(Message::Pong(payload)).await;
            }
            Item::Msg(Message::Close(_)) => break,
            Item::Msg(_) => {}
        }
    }
    // pending 的 sender 随 manager 结束一起丢弃：等待方收到 oneshot 断开错误。
}

/// 发一条不等待应答的命令。无论有无剩余形态都登记跟踪——应答（成功或失败）
/// 都要清记录，长期页面高频 XHR 不清理就是无界增长。
async fn send_fire_and_forget(
    sink: &mut futures::stream::SplitSink<Ws, Message>,
    next_id: &mut u64,
    fetch_retry: &mut HashMap<u64, FetchRetry>,
    request_id: &str,
    remaining: std::vec::IntoIter<Value>,
    params: Value,
) {
    *next_id += 1;
    let id = *next_id;
    fetch_retry.insert(
        id,
        FetchRetry {
            request_id: request_id.to_string(),
            attempts: remaining,
        },
    );
    let frame = json!({ "id": id, "method": "Fetch.continueRequest", "params": params });
    if let Err(error) = sink.send(Message::Text(frame.to_string())).await {
        tracing::warn!("CDP WebSocket 写失败（Fetch 放行）: {error}");
    }
}

/// Fetch.requestPaused：改写头后放行。形态序列：HeaderEntry[]（CDP ≥ 126）→
/// object（旧版）→ 无头原样放行。
async fn handle_fetch_paused(
    sink: &mut futures::stream::SplitSink<Ws, Message>,
    next_id: &mut u64,
    fetch_retry: &mut HashMap<u64, FetchRetry>,
    event: &Value,
) {
    let Some(request_id) = event
        .get("params")
        .and_then(|p| p.get("requestId"))
        .and_then(Value::as_str)
    else {
        return;
    };
    let headers = event
        .get("params")
        .and_then(|p| p.get("request"))
        .and_then(|r| r.get("headers"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let stripped = strip_x_requested_with(&headers);
    let attempts = vec![
        json!({ "requestId": request_id, "headers": header_entries(&stripped) }),
        json!({ "requestId": request_id, "headers": stripped }),
    ];
    let mut iter = attempts.into_iter();
    let Some(first) = iter.next() else {
        return;
    };
    send_fire_and_forget(sink, next_id, fetch_retry, request_id, iter, first).await;
}

// ---------------------------------------------------------------------------
// 传输抽象 + 桌面实现
// ---------------------------------------------------------------------------

/// 只拦文档与页面自身发起的 API 请求（Google 风控看的就是这些）；图片/样式/
/// 脚本不进拦截器，不给页面加载添延迟。
fn fetch_patterns() -> Value {
    json!([
        { "urlPattern": "*", "resourceType": "Document", "requestStage": "Request" },
        { "urlPattern": "*", "resourceType": "XHR", "requestStage": "Request" },
        { "urlPattern": "*", "resourceType": "Fetch", "requestStage": "Request" }
    ])
}

/// DevTools 传输：确保浏览器内核在跑，交出「已连到 DevTools 服务器、完成
/// /json/list 探测」的原始流 + page target id（WS 握手由协议层统一做）。
#[async_trait::async_trait]
pub trait DevtoolsTransport: Send + Sync {
    async fn connect(&self) -> Result<(RawStream, String), String>;
    /// 销毁内核（browser_close；安卓销 WebView、桌面杀无头进程）。
    async fn shutdown(&self) -> Result<(), String>;
    /// 截图落点目录（工作区内，如 <agent>/browser）。
    fn screenshot_dir(&self) -> std::path::PathBuf;
    /// 截图到 dest（PNG）。安卓按悬浮窗挂载状态分流（attached→CDP capture /
    /// 离屏→View.draw），桌面走 Page.captureScreenshot。返回人读结果文案。
    async fn capture_screenshot(
        &self,
        session: &Session,
        dest: &std::path::Path,
    ) -> Result<String, String>;
    /// Google 风控页命中时的宿主外呼（安卓：高优通知 + 自动展开悬浮窗供人工
    /// 过码；桌面无悬浮窗能力，空实现——park 仍等待 reCAPTCHA 自动放行/超时）。
    async fn notify_captcha(&self, _url: &str) {}
    /// 宿主设备的真实 CSS 视口（宽, 高, dpr）：会话建立时用
    /// Emulation.setDeviceMetricsOverride 钉住渲染视口，使 innerWidth/innerHeight
    /// 与真机 Chrome Mobile 一致。桌面无头实例窗口自洽，返回 None 跳过。
    fn device_metrics(&self) -> Option<(i64, i64, f64)> {
        None
    }
    /// WebView 是否挂载在悬浮窗面板里（attached = 有真实窗口 + 活跃合成器）。
    /// 移动端输入分流依据：attached 态合成手势（synthesize*）真实生效；离屏
    /// 态一切注入事件 ack 照常但滚动/点击零效果（真机实测：合成器不活跃），
    /// 须走 JS 兜底。桌面无此概念，默认 false（桌面不查此标志）。
    async fn overlay_attached(&self) -> bool {
        false
    }
}

/// CDP `Page.captureScreenshot` → PNG 落盘（传输双轨的 CDP 轨：桌面无头实例
/// 与安卓悬浮窗 attached 态都有真实合成器帧）。返回 base64 解码字节数。
pub async fn capture_screenshot_via_cdp(
    session: &Session,
    dest: &std::path::Path,
) -> Result<usize, String> {
    let reply = session
        .call(
            "Page.captureScreenshot",
            json!({ "format": "png" }),
            Duration::from_secs(20),
        )
        .await?;
    let data = reply
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| "截图无数据（离屏渲染未就绪？）".to_string())?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| format!("解码截图失败: {e}"))?;
    tokio::fs::write(dest, &bytes)
        .await
        .map_err(|e| format!("写入截图失败: {e}"))?;
    Ok(bytes.len())
}

/// 桌面端传输：拉起本机 Chrome/Edge 实例，经 TCP DevTools 端口驱动。
/// 浏览器可执行文件按 zcode cdp 后端同款的候选路径表解析，可用
/// `RCLAW_BROWSER_EXE` 覆盖。两种形态：无头（默认，agent 专用）与可见
/// （`set_visible(true)`：真实浏览器窗口，用户手动上网与 agent 共用同一
/// 实例/会话——「像 Firefox 一样上网」的桌面形态；切换经 close + 重连生效）。
pub struct HeadlessChromiumTransport {
    inner: AsyncMutex<Option<RunningChromium>>,
    screenshot_dir: std::path::PathBuf,
    profile_dir: std::path::PathBuf,
    /// 可见模式：true = 下次拉起带窗口的真实浏览器（共享给人用）。
    visible: std::sync::atomic::AtomicBool,
    /// 已关闭（R22-02）：关闭后本实例**永久禁止**重建 CDP 连接，防止旧窗口的
    /// 迟到导航/求值把浏览器重新拉起来。`Arc` 共享给启动任务：关闭与启动在
    /// 同一把 `HEADLESS_CHILD` 锁下原子判定（R24-02）。
    closed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 临时实例（登录/验证码）：关闭即永久销毁；共享实例关闭后允许重建（R23-06）。
    permanent: bool,
    /// Windows 登录只允许接入宿主从本实例显式创建的页。
    bind_login_page: bool,
    /// 本次启动实际选中的可执行身份（R27-04）：查杀/判活优先按它匹配，不依赖
    /// 关闭时刻的候选清单仍然可用（env 覆盖可能已撤销）。
    #[cfg(windows)]
    chosen_exe: std::sync::Mutex<Option<String>>,
    /// 端口就绪时核验到的**实际持有者**映像（R30-06）：启动器交接后的分离进程
    /// 可能是候选表外的自定义 Chromium——按 profile 实参核对后登记在这里，
    /// 供关闭/查杀/判活/重置复核（确认过持有本 profile 的映像可查杀）。
    #[cfg(windows)]
    holder_exes: std::sync::Mutex<Vec<String>>,
    /// 持有者核验查询失败（R30-06）：判活为 Dead 时降级 Unknown（无法证明
    /// 已退净就保留目录/不放行关闭）。
    #[cfg(windows)]
    /// 一次成功核验记录的持有者 pid（R31-03/R31-05）：写进 profile 目录的
    /// `rclaw-holder.json` 供历史清扫跨重启复核；进程级表见
    /// [`HEADLESS_HOLDERS`]。
    #[cfg(windows)]
    holder_pids: std::sync::Mutex<Vec<u32>>,
    /// DevTools 调试端口（R33-03）：关闭路径用它重捕监听进程 pid（不依赖
    /// CommandLine 的独立证据），命令行不可读的持有者也拦得住。
    #[cfg(windows)]
    devtools_port: std::sync::Mutex<Option<u16>>,
    /// 启动时刻捕获的监听端口属主 pid（R34-02）：启动瞬间端口刚由本浏览器
    /// 占据，属主可信；关闭重查用它与重捕到的 pid 比对确认归属。
    #[cfg(windows)]
    listener_pids: std::sync::Mutex<Vec<u32>>,
}

struct RunningChromium {
    /// `http://127.0.0.1:<port>`（/json/list 与 WS 握手同端口）。
    endpoint: String,
    /// 登录浏览器报告端口就绪时的 PID 和创建时间。
    login_owner: Option<(u32, i64)>,
    /// 本次浏览器写入 DevToolsActivePort 的浏览器级标识。
    login_browser_path: Option<String>,
    /// 创建命令提交后先记未确认，避免超时或调用取消后再创建一个登录页。
    login_page: Option<Result<String, String>>,
}

/// 进程级登记的子进程：app 退出钩子（[`kill_headless_processes`]）唯一所有者，
/// 实例侧只留 endpoint（重连复用）。Edge 155 起「启动器进程」会立即退出并
/// 把真浏览器拉成分离进程——child 句柄随之失效，故连 profile 目录一起登记，
/// 关闭时按命令行引用兜底查杀分离进程。
static HEADLESS_CHILD: std::sync::Mutex<Vec<(std::process::Child, std::path::PathBuf)>> =
    std::sync::Mutex::new(Vec::new());

/// 进程级「profile → 已核验持有者 (映像, pid)」登记（R31-05）：launch 核验
/// 成功后写入，app 退出钩子按它把候选表外的自定义交接持有者一并查杀。
#[cfg(windows)]
type HolderRegistry = std::collections::HashMap<std::path::PathBuf, Vec<(String, u32)>>;

#[cfg(windows)]
static HEADLESS_HOLDERS: std::sync::LazyLock<std::sync::Mutex<HolderRegistry>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 杀掉**全部**登记的无头 Chromium（app 退出钩子）。
pub fn kill_headless_processes() {
    #[allow(unused_mut)]
    let mut exes: Vec<String> = HeadlessChromiumTransport::candidate_exes()
        .iter()
        .map(|path| normalized_exe_identity(path))
        .collect();
    let registered = {
        let mut guard = match HEADLESS_CHILD.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        std::mem::take(&mut *guard)
    };
    // 退出查杀的 profile 并集（R32-05）：child 表 + 持有者表——child 条目可能
    // 已被关闭流程消费而窗口仍存活，只剩持有者登记可循。
    #[cfg(windows)]
    let holder_profiles: Vec<(std::path::PathBuf, Vec<String>)> = match HEADLESS_HOLDERS.lock() {
        Ok(guard) => guard
            .iter()
            .map(|(profile, holders)| {
                (
                    profile.clone(),
                    holders.iter().map(|(exe, _)| exe.clone()).collect(),
                )
            })
            .collect(),
        Err(poisoned) => poisoned
            .into_inner()
            .iter()
            .map(|(profile, holders)| {
                (
                    profile.clone(),
                    holders.iter().map(|(exe, _)| exe.clone()).collect(),
                )
            })
            .collect(),
    };
    #[cfg(not(windows))]
    let holder_profiles: Vec<(std::path::PathBuf, Vec<String>)> = Vec::new();
    // 逐 profile 查杀：身份集合 = 候选 + 该 profile 的已核验持有者映像。
    let mut seen: Vec<std::path::PathBuf> = Vec::new();
    for (mut child, profile) in registered {
        let _ = child.kill();
        let _ = child.wait();
        if !seen.contains(&profile) {
            seen.push(profile.clone());
        }
        let mut profile_exes: Vec<String> = exes.clone();
        if let Some((_, holder_exes)) = holder_profiles.iter().find(|(p, _)| p == &profile) {
            for exe in holder_exes {
                if !profile_exes.contains(exe) {
                    profile_exes.push(exe.clone());
                }
            }
        }
        // 启动器交接后真浏览器是分离进程，child 杀不到：按命令行引用
        // profile 目录兜底查杀（启动清扫同款机制；同步执行，关闭路径
        // 多花 ~1s 可接受）。只杀不删——profile 留着养 Cookie 信誉。
        kill_orphans_holding_profile(&profile, false, &profile_exes);
    }
    // 只剩持有者登记的 profile（child 条目已被消费）：同样按身份集合查杀。
    for (profile, holder_exes) in &holder_profiles {
        if seen.contains(profile) {
            continue;
        }
        let mut profile_exes: Vec<String> = exes.clone();
        for exe in holder_exes {
            if !profile_exes.contains(exe) {
                profile_exes.push(exe.clone());
            }
        }
        kill_orphans_holding_profile(profile, false, &profile_exes);
    }
}

/// 启动中的 profile（R23-03/R24-02）：每次启动登记一个**自己的取消位**。
/// 把 child 登记进 [`HEADLESS_CHILD`] 之前必须在这把锁下复核取消/关闭；任务
/// 结束时只撤销自己那一份登记（同 profile 的新启动不会被旧任务清掉）。
static HEADLESS_LAUNCHING: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<
            std::path::PathBuf,
            std::sync::Arc<std::sync::atomic::AtomicBool>,
        >,
    >,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 本次启动的登记（R25-03）：随阻塞闭包一起移交，闭包未开始便被丢弃时
/// Drop 也会撤销登记；任务真正结束时撤销自己的那一份（Arc 身份比较）。
struct LaunchRegistration {
    profile: std::path::PathBuf,
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for LaunchRegistration {
    fn drop(&mut self) {
        launching_end(&self.profile, &self.flag);
    }
}

/// 原子领取空闲登记（R25-03）：已有在途启动时返回 None（绝不覆盖）。
fn launching_begin(profile: &std::path::Path) -> Option<LaunchRegistration> {
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut guard = HEADLESS_LAUNCHING.lock().ok()?;
    if guard.contains_key(profile) {
        return None;
    }
    guard.insert(profile.to_path_buf(), flag.clone());
    Some(LaunchRegistration {
        profile: profile.to_path_buf(),
        flag,
    })
}

fn launching_end(profile: &std::path::Path, flag: &std::sync::Arc<std::sync::atomic::AtomicBool>) {
    if let Ok(mut guard) = HEADLESS_LAUNCHING.lock() {
        if guard
            .get(profile)
            .map(|current| std::sync::Arc::ptr_eq(current, flag))
            .unwrap_or(false)
        {
            guard.remove(profile);
        }
    }
}

/// 取消**当前**在途启动（关闭流程/外层超时用）。迟到创建由任务自己关停。
fn launching_cancel(profile: &std::path::Path) -> bool {
    if let Ok(guard) = HEADLESS_LAUNCHING.lock() {
        if let Some(flag) = guard.get(profile) {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            return true;
        }
    }
    false
}

fn is_launching(profile: &std::path::Path) -> bool {
    HEADLESS_LAUNCHING
        .lock()
        .map(|guard| guard.contains_key(profile))
        .unwrap_or(false)
}

/// 有界等待在途启动真正结束（R24-02）：目录重置/重试/关闭都必须等它收尾，
/// 否则会在任务后面清掉 profile 或漏杀它刚拉起的进程。
async fn wait_launch_finished(profile: &std::path::Path, budget: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + budget;
    loop {
        if !is_launching(profile) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// 候选可执行文件的规范身份（R26-03/R27-04）：优先 `canonicalize`（绝对路径、
/// 解析相对路径/别名），统一成反斜杠，并把 Windows 扩展路径前缀还原成普通
/// DOS 路径（`\\?\C:\...` → `C:\...`；`\\?\UNC\\srv\share` → `\\srv\share`）——
/// CIM 的 `ExecutablePath` 是普通路径，两侧用同一规范化才能对上；大小写
/// 不敏感由 PowerShell `-contains/-ieq` 负责。
#[cfg_attr(not(windows), allow(dead_code))]
fn normalized_exe_identity(path: &std::path::Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut text = resolved.to_string_lossy().replace('/', "\\");
    if let Some(rest) = text.strip_prefix("\\\\?\\UNC\\") {
        text = format!("\\\\{rest}");
    } else if let Some(rest) = text.strip_prefix("\\\\?\\") {
        text = rest.to_string();
    }
    text
}

/// 有界 PowerShell 执行（R32-09/R33-02/R33-08）：
/// - 脚本经**临时文件**以 `-File` 传入——命令行只有路径，历史清扫的长脚本
///   不再受 32767 字符命令行上限与 stdin 管道缓冲约束，同步写管道无法在
///   计时开始前阻塞；
/// - stdout/stderr 双管道由后台线程排空到 EOF（处理继承管道的 CIM 子孙：
///   读不到 EOF 就在排空预算内放弃该线程），返回值由**退出状态 + 实际读
///   到的字节**构造，读错误传播为 Err——半截输出绝不当结论（R33-02）；
/// - 执行、排空与清理共用同一截止：超时 kill 掉子进程后**不**无界 wait
///   （句柄随 Child 释放），一律返回 Err（未确认）；spawn 返回即释放 env
///   读锁（R33-08），不再挡住宿主注入凭据的写锁。
#[cfg(windows)]
fn run_powershell_bounded(script: &str, budget: Duration) -> Result<std::process::Output, String> {
    // 同步准备（脚本落盘、env 锁、spawn）、执行与收尾放进**工作任务**
    // （R35-07）：调用方按截止限时等结果——单个慢系统调用不再拖住调用方
    // 越过预算；工作任务自己按同一截止在各阶段复查并在超时路径终止子进程，
    // 迟到的结果由发送失败静默丢弃。
    let deadline = std::time::Instant::now() + budget;
    let (tx, rx) = std::sync::mpsc::channel::<Result<std::process::Output, String>>();
    let script = script.to_string();
    std::thread::spawn(move || {
        let _ = tx.send(run_powershell_bounded_worker(&script, deadline));
    });
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    match rx.recv_timeout(remaining) {
        // 交付前复查截止（R36-06）：预算耗尽的成功结果不采纳（失败结果照
        // 常交付——失败不是任何退净结论）。
        Ok(Ok(output)) => {
            if deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
            {
                Err("PowerShell 执行超时".to_string())
            } else {
                Ok(output)
            }
        }
        Ok(Err(error)) => Err(error),
        Err(_) => Err("PowerShell 执行超时".to_string()),
    }
}

/// 工作任务本体：全部同步工作都按同一截止折算剩余时间执行。
#[cfg(windows)]
fn run_powershell_bounded_worker(
    script: &str,
    deadline: std::time::Instant,
) -> Result<std::process::Output, String> {
    use std::os::windows::process::CommandExt as _;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::sync::mpsc;
    static SCRIPT_SEQ: AtomicU64 = AtomicU64::new(0);
    // 工作任务自己的截止已过：不再启动（R35-08 同源原则）。
    if deadline
        .saturating_duration_since(std::time::Instant::now())
        .is_zero()
    {
        return Err("PowerShell 执行超时".to_string());
    }
    static SCRIPT_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    let dir = SCRIPT_DIR.get_or_init(|| std::env::temp_dir().join("rclaw-ps-scripts"));
    std::fs::create_dir_all(dir).map_err(|e| format!("无法创建 PowerShell 脚本目录: {e}"))?;
    // 目录创建晚返回后不再写脚本（R36-06）。
    if deadline
        .saturating_duration_since(std::time::Instant::now())
        .is_zero()
    {
        return Err("PowerShell 执行超时".to_string());
    }
    let seq = SCRIPT_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let script_path = dir.join(format!("ps_{}_{}.ps1", std::process::id(), seq));
    if let Err(error) = std::fs::write(&script_path, script.as_bytes()) {
        // 半截脚本也不能残留（R34-07）。
        let _ = std::fs::remove_file(&script_path);
        return Err(format!("无法写入 PowerShell 脚本: {error}"));
    }
    // 收尾统一走这里：无论成败，脚本文件都要清掉（不残留临时目录）。
    let cleanup_script = |result: Result<std::process::Output, String>| {
        if let Err(error) = std::fs::remove_file(&script_path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::debug!("清理 PowerShell 脚本文件失败: {error}");
            }
        }
        result
    };
    let mut powershell = std::process::Command::new("powershell");
    powershell
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &script_path.to_string_lossy(),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .creation_flags(0x0800_0000);
    // env 读锁受剩余预算约束（R34-07）：写侧长持锁时按未确认返回，不无界
    // 阻塞；拿到锁再复核截止。
    let Some(_spawn_guard) = crate::env_guard::spawn_read_guard_bounded(
        deadline.saturating_duration_since(std::time::Instant::now()),
    ) else {
        return cleanup_script(Err("PowerShell 启动前等待环境锁超时".to_string()));
    };
    if deadline
        .saturating_duration_since(std::time::Instant::now())
        .is_zero()
    {
        return cleanup_script(Err("PowerShell 启动前预算耗尽".to_string()));
    }
    crate::env_guard::scrub_std_command(&mut powershell);
    // 环境过滤（denylist 互斥）晚返回后不再 spawn（R36-06）。
    if deadline
        .saturating_duration_since(std::time::Instant::now())
        .is_zero()
    {
        return cleanup_script(Err("PowerShell 启动前预算耗尽".to_string()));
    }
    let spawn_result = powershell.spawn();
    // spawn 已返回：立即释放 env 读锁（R33-08）。
    drop(_spawn_guard);
    let mut child = match spawn_result {
        Ok(child) => child,
        Err(error) => {
            return cleanup_script(Err(format!("无法启动 PowerShell: {error}")));
        }
    };
    // spawn 返回时已过期：发出终止后**不做无期限 wait**（R37-07，与普通
    // 超时分支同法——句柄随 Child 释放，脚本照常清理）。
    if deadline
        .saturating_duration_since(std::time::Instant::now())
        .is_zero()
    {
        let _ = child.kill();
        return cleanup_script(Err("PowerShell 执行超时".to_string()));
    }
    // 后台排空：stdout 与 stderr **各自独立线程**（R34-07）——一条写满不再
    // 拖住另一条的 EOF；读取失败也带回（R33-02）。
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (tx_out, rx_out) = mpsc::channel::<Result<Vec<u8>, String>>();
    let (tx_err, rx_err) = mpsc::channel::<Result<Vec<u8>, String>>();
    if let Some(mut out) = stdout_pipe {
        std::thread::spawn(move || {
            use std::io::Read as _;
            let mut buf = Vec::new();
            let result = match out.read_to_end(&mut buf) {
                Ok(_) => Ok(buf),
                Err(error) => Err(format!("读取 PowerShell stdout 失败: {error}")),
            };
            let _ = tx_out.send(result);
        });
    } else {
        let _ = tx_out.send(Ok(Vec::new()));
    }
    if let Some(mut err) = stderr_pipe {
        std::thread::spawn(move || {
            use std::io::Read as _;
            let mut buf = Vec::new();
            let result = match err.read_to_end(&mut buf) {
                Ok(_) => Ok(buf),
                Err(error) => Err(format!("读取 PowerShell stderr 失败: {error}")),
            };
            let _ = tx_err.send(result);
        });
    } else {
        let _ = tx_err.send(Ok(Vec::new()));
    }
    // try_wait 轮询（同一截止，轮询睡眠按剩余时长截断，R34-07）；超时/出错
    // 都先终止子进程，绝不再无界 wait（R33-08/R34-07）。
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    let _ = child.kill();
                    return cleanup_script(Err("PowerShell 执行超时".to_string()));
                }
                std::thread::sleep(Duration::from_millis(20).min(remaining));
            }
            Err(error) => {
                let _ = child.kill();
                break Err(error.to_string());
            }
        }
    };
    let status = match status {
        Ok(status) => status,
        Err(error) => return cleanup_script(Err(error)),
    };
    // 输出排空：两次接收**各自**按剩余预算等待（R35-07：不再复用同一份剩余
    // 时长）；继承管道的后代拖住 EOF 时放弃该线程（Err = 未确认）。
    let stdout_buf = match rx_out.recv_timeout(
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .min(Duration::from_secs(5)),
    ) {
        Ok(Ok(buf)) => buf,
        Ok(Err(error)) => return cleanup_script(Err(error)),
        Err(_) => return cleanup_script(Err("PowerShell 输出读取超时".to_string())),
    };
    let stderr_buf = match rx_err.recv_timeout(
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .min(Duration::from_secs(5)),
    ) {
        Ok(Ok(buf)) => buf,
        Ok(Err(error)) => return cleanup_script(Err(error)),
        Err(_) => return cleanup_script(Err("PowerShell 输出读取超时".to_string())),
    };
    // 成功返回前复查截止（R35-07）：预算耗尽的数据不作为结论。
    if deadline
        .saturating_duration_since(std::time::Instant::now())
        .is_zero()
    {
        return cleanup_script(Err("PowerShell 执行超时".to_string()));
    }
    cleanup_script(Ok(std::process::Output {
        status,
        stdout: stdout_buf,
        stderr: stderr_buf,
    }))
}

/// Windows pid 判活（R33-03/R34-01）：OpenProcess（查询 + SYNCHRONIZE）+
/// `WaitForSingleObject(0)`——已退出进程的句柄是 signaled 态（立即返回
/// WAIT_OBJECT_0），判活不依赖 CommandLine。等待结果**三态显式区分**
/// （R34-01）：WAIT_TIMEOUT = 存活；WAIT_OBJECT_0 = 已退出；
/// WAIT_FAILED/其它 = 无法探测 → 保守存活（绝不据此判死）。打开失败按
/// 错误码区分：参数非法/句柄无效 = 确定不存在（判死）；拒绝访问等其余
/// 错误 = 无法探测 → 保守存活。
#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    const ERROR_INVALID_HANDLE: u32 = 6;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    if pid == 0 {
        return false;
    }
    // CloseHandle 用 isize 签名（与 crate 内 trusted_dir 的既有声明一致，
    // 避免 clashing_extern_declarations）。
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(
            dwdesiredaccess: u32,
            binherithandle: i32,
            dwprocessid: u32,
        ) -> *mut core::ffi::c_void;
        fn WaitForSingleObject(hhandle: *mut core::ffi::c_void, dwmilliseconds: u32) -> u32;
        fn CloseHandle(handle: isize) -> i32;
        fn GetLastError() -> u32;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            // 只有「pid 不存在」能判死；其余（拒绝访问等）无法探测 → 保守存活。
            let error = GetLastError();
            return !matches!(error, ERROR_INVALID_HANDLE | ERROR_INVALID_PARAMETER);
        }
        let running = match WaitForSingleObject(handle, 0) {
            WAIT_OBJECT_0 => false,
            WAIT_TIMEOUT => true,
            // WAIT_FAILED 等：无法探测 → 保守存活（绝不据此判死）。
            _ => true,
        };
        let _ = CloseHandle(handle as isize);
        running
    }
}

/// 捕获 DevTools 监听端口的属主候选（R33-03/R34-02/R35-01）：查询失败与
/// 「无监听」严格区分（`-ErrorAction Stop`——非终止错误也进 catch，绝不把
/// 查询失败当「无监听」）；只认 **127.0.0.1**（CDP 实际连接的地址；IPv6
/// 回环与其它地址上的同端口监听不是我们的）。返回
/// `(pid, 进程名)` 候选对——**归属确认由调用方完成**（启动时刻刚拉起 =
/// 可信；关闭重查必须与已登记 pid 比对，R34-02），进程名仅供诊断。
#[cfg(windows)]
fn capture_port_owner(port: u16) -> Result<Option<Vec<(u32, String)>>, String> {
    let script = format!(
        "$ErrorActionPreference = 'Stop'; try {{ [Console]::OutputEncoding = [Text.Encoding]::UTF8; $conns = @(Get-NetTCPConnection -State Listen -ErrorAction Stop | Where-Object {{ $_.LocalAddress -eq '127.0.0.1' -and $_.LocalPort -eq {port} }}); $owners = @(); foreach ($c in $conns) {{ $owner = $c.OwningProcess; if ($owner) {{ $name = ''; try {{ $name = (Get-Process -Id $owner -ErrorAction Stop).ProcessName + '.exe' }} catch {{ $name = '' }}; $owners += ([string]$owner + '^' + $name) }} }}; if ($owners.Count -eq 0) {{ Write-Output '__no_listener__' }} else {{ Write-Output ($owners -join '|') }} }} catch {{ Write-Output '__query_failed__' }}",
    );
    let output = run_powershell_bounded(&script, Duration::from_secs(8))?;
    if !output.status.success() {
        return Err("端口属主查询异常退出".to_string());
    }
    let stdout =
        String::from_utf8(output.stdout).map_err(|_| "端口属主查询输出编码错误".to_string())?;
    let stdout = stdout.trim().to_string();
    if stdout.is_empty() {
        return Err("端口属主查询输出协议错误".to_string());
    }
    if stdout == "__query_failed__" {
        return Err("端口属主查询异常".to_string());
    }
    if stdout == "__no_listener__" {
        return Ok(None);
    }
    let mut owners = Vec::new();
    for part in stdout.split('|') {
        let part = part.trim();
        if part.is_empty() {
            return Err("端口属主查询输出协议错误".to_string());
        }
        let Some((pid_text, name)) = part.rsplit_once('^') else {
            return Err("端口属主查询输出协议错误".to_string());
        };
        let Ok(pid) = pid_text.trim().parse::<u32>() else {
            return Err("端口属主查询输出协议错误".to_string());
        };
        if pid == 0 {
            return Err("端口属主查询输出协议错误".to_string());
        }
        if !owners.iter().any(|(known, _)| known == &pid) {
            owners.push((pid, name.trim().to_string()));
        }
    }
    if owners.is_empty() {
        return Err("端口属主查询输出协议错误".to_string());
    }
    Ok(Some(owners))
}

/// 端口就绪后核验 profile 的实际持有者（R30-06/R31-03/R31-10/R33-02/R34-06）：
/// 返回所有「argv 实参验证持有本 profile」的进程 (映像, pid)。输出协议：
/// 确认无持有者 → `__no_holders__`；profile 命中但 ExecutablePath 不可读 →
/// `__unverified__^pid`（身份不全也是存活证据，R33-03）；查询异常 →
/// `__query_failed__`；映像与 pid 用 `^` 连接、条目用 `|` 连接（Windows
/// 路径不可能含两者）。解析**严格**（R34-06）：只接受退出成功 + UTF-8 +
/// 非空条目/非空映像/正 pid——空条目、尾分隔符、空映像、零 pid、损坏编码
/// 一律协议错误（Err），调用方降级 Unknown，绝不判 Dead。脚本固定 UTF-8
/// 输出编码。查询进程**自带截止时间**（R31-10：超时杀掉并回收子进程再返
/// 回 Err，不留挂起的 PowerShell 与阻塞线程）。
#[cfg(windows)]
fn verify_profile_holder(
    profile_dir: &std::path::Path,
    known_pids: &[u32],
) -> Result<(Vec<(String, u32)>, bool), String> {
    use base64::Engine as _;
    let b64 =
        base64::engine::general_purpose::STANDARD.encode(profile_dir.to_string_lossy().as_bytes());
    // 盲区检测的输入（R36-02）：候选浏览器进程名 + 已核验持有者 pid——命名
    // 进程的命令行不可读/argv 解析失败 = 枚举有盲区，结果不完整。
    let names: Vec<String> = HeadlessChromiumTransport::candidate_exes()
        .iter()
        .map(|path| {
            std::path::Path::new(&normalized_exe_identity(path))
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        })
        .filter(|n| !n.is_empty())
        .collect();
    let names_b64 = base64::engine::general_purpose::STANDARD.encode(
        serde_json::to_string(&names)
            .unwrap_or_else(|_| "[]".to_string())
            .as_bytes(),
    );
    let pids_b64 = base64::engine::general_purpose::STANDARD.encode(
        serde_json::to_string(&known_pids.to_vec())
            .unwrap_or_else(|_| "[]".to_string())
            .as_bytes(),
    );
    let script = format!(
        "$ErrorActionPreference = 'Stop'; try {{ [Console]::OutputEncoding = [Text.Encoding]::UTF8;          $sig = 'using System;using System.Runtime.InteropServices;public class ArgvW{{          [System.Runtime.InteropServices.DllImport(\"shell32.dll\", SetLastError=true)]          public static extern IntPtr CommandLineToArgvW([System.Runtime.InteropServices.MarshalAs(System.Runtime.InteropServices.UnmanagedType.LPWStr)] string cmd, out int argc);          [System.Runtime.InteropServices.DllImport(\"kernel32.dll\")]          public static extern IntPtr LocalFree(IntPtr h);}}';          Add-Type -TypeDefinition $sig;          function Get-Argv([string]$cl) {{ $n = 0;          $p = [ArgvW]::CommandLineToArgvW($cl, [ref]$n);          if ($p -eq [IntPtr]::Zero) {{ return $null }};          try {{ $a = New-Object 'string[]' $n;          for ($i = 0; $i -lt $n; $i++) {{          $q = [Runtime.InteropServices.Marshal]::ReadIntPtr($p, $i * [IntPtr]::Size);          $a[$i] = [Runtime.InteropServices.Marshal]::PtrToStringUni($q) }};          return $a }} finally {{ [void][ArgvW]::LocalFree($p) }} }};          function Norm-Exe([string]$p) {{          if (-not $p) {{ return '' }};          $p = $p -replace '/', '\\';          if ($p.StartsWith('\\\\?\\UNC\\', [StringComparison]::OrdinalIgnoreCase)) {{ return '\\\\' + $p.Substring(8) }};          if ($p.StartsWith('\\\\?\\', [StringComparison]::OrdinalIgnoreCase)) {{ return $p.Substring(4) }};          return $p }};          function Find-ProfileArg([string]$cl) {{          if (-not $cl) {{ return $null }};          $t = Get-Argv $cl;          if ($null -eq $t) {{ return '__argv__' }};          $t = @($t); $dir = $null;          for ($i = 1; $i -lt $t.Count; $i++) {{          if ($t[$i] -eq '--') {{ break }};          if ($t[$i] -and $t[$i].StartsWith('--user-data-dir=')) {{ $dir = $t[$i].Substring(16) }}          }};          if (-not $dir) {{ return $null }};          return (Norm-Exe $dir) }};          $names = ConvertFrom-Json -InputObject ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{names_b64}')));          $known = ConvertFrom-Json -InputObject ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{pids_b64}')));          $d = Norm-Exe ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{b64}')));          $out = @();          $blind = 0;          Get-CimInstance Win32_Process | ForEach-Object {{          $cl = $_.CommandLine;          $exe = $_.ExecutablePath;          $pname = $_.Name;          $relevant = (($pname) -and ($names -contains $pname)) -or (($known -contains [int]$_.ProcessId));          if ($relevant -and -not $cl) {{ $blind = 1 }};          if ($relevant -and $cl -and ((Get-Argv $cl) -eq $null)) {{ $blind = 1 }};          if (-not $cl) {{ return }};          $val = Find-ProfileArg $cl;          if ($val -and ($val -ne '__argv__') -and ($val -ieq $d)) {{          if ($exe) {{ $out += ($exe + '^' + $_.ProcessId) }} else {{ $out += ('__unverified__' + '^' + $_.ProcessId) }}          }}          }};          if ($out.Count -eq 0) {{ Write-Output '__no_holders__' }} else {{ Write-Output ($out -join '|') }}          if ($blind -eq 1) {{ Write-Output '__blind__' }}          }} catch {{ Write-Output '__query_failed__' }}",
    );
    let output = run_powershell_bounded(&script, Duration::from_secs(8))?;
    // 只接受**退出成功**且符合协议的结果（R33-02/R34-06）：空输出/非零退
    // 出/协议破坏一律按查询失败处理，调用方降级 Unknown（绝不判 Dead）。
    if !output.status.success() {
        return Err("持有者核验 PowerShell 异常退出".to_string());
    }
    // 严格 UTF-8（R34-06）：脚本已固定 UTF-8 输出编码；损坏编码 = 协议破坏。
    let text =
        String::from_utf8(output.stdout).map_err(|_| "持有者核验输出编码错误".to_string())?;
    if text.trim().is_empty() {
        // 脚本协议要求总有一个标记输出：空 = 协议破坏。
        return Err("持有者核验输出协议错误".to_string());
    }
    // 尾行协议（R36-02/R37-06/R38-07）：按**原始行**分帧——载荷一行，或载
    // 荷 + **恰好一行**原样的 `__blind__`。裁剪会吞掉空行/带空白的标记行
    //（多余的行仍可能得到 covered = true），这里不做整体 trim、标记按原始
    // 内容精确匹配：任何额外行（空行、空白行、装饰过的标记、重复标记）=
    // 协议破坏（Err），绝不当 covered = true。
    let mut lines = text.lines();
    let payload = lines.next().unwrap_or_default().trim().to_string();
    let rest: Vec<&str> = lines.collect();
    let covered = match rest.as_slice() {
        [] => true,
        ["__blind__"] => false,
        _ => return Err("持有者核验输出协议错误".to_string()),
    };
    if payload == "__query_failed__" {
        return Err("持有者核验查询异常".to_string());
    }
    if payload == "__no_holders__" {
        return Ok((Vec::new(), covered));
    }
    let mut holders = Vec::new();
    for part in payload.split('|') {
        let part = part.trim();
        // 空条目 / 尾分隔条目 = 协议破坏（R34-06），不再跳过。
        if part.is_empty() {
            return Err("持有者核验输出协议错误".to_string());
        }
        let Some((exe, pid_text)) = part.rsplit_once('^') else {
            return Err("持有者核验输出协议错误".to_string());
        };
        if exe.trim().is_empty() {
            return Err("持有者核验输出协议错误".to_string());
        }
        let Ok(pid) = pid_text.trim().parse::<u32>() else {
            return Err("持有者核验输出协议错误".to_string());
        };
        if pid == 0 {
            return Err("持有者核验输出协议错误".to_string());
        }
        holders.push((normalized_exe_identity(std::path::Path::new(exe)), pid));
    }
    Ok((holders, covered))
}

/// 单 pid 的归属核验（R35-01）：`Ok(Some((映像, pid)))` = 该进程的有效
/// profile 实参确认持有（映像不可读时为 `__unverified__` 占位）；
/// `Ok(None)` = 确认不持有；`Err` = 命令行不可读 / 查询失败（无法排除，
/// 调用方按待确认处理，绝不据此判死）。
#[cfg(windows)]
fn verify_pid_holds_profile(
    pid: u32,
    profile_dir: &std::path::Path,
) -> Result<Option<(String, u32)>, String> {
    use base64::Engine as _;
    let b64 =
        base64::engine::general_purpose::STANDARD.encode(profile_dir.to_string_lossy().as_bytes());
    // 复用核验脚本的 ArgvW/Get-Argv/Norm-Exe/Find-ProfileArg 定义（取自同
    // 一套源码文本，保持同一套解析语义）。
    let script = format!(
        "$ErrorActionPreference = 'Stop'; try {{ [Console]::OutputEncoding = [Text.Encoding]::UTF8;          $sig = 'using System;using System.Runtime.InteropServices;public class ArgvW{{          [System.Runtime.InteropServices.DllImport(\"shell32.dll\", SetLastError=true)]          public static extern IntPtr CommandLineToArgvW([System.Runtime.InteropServices.MarshalAs(System.Runtime.InteropServices.UnmanagedType.LPWStr)] string cmd, out int argc);          [System.Runtime.InteropServices.DllImport(\"kernel32.dll\")]          public static extern IntPtr LocalFree(IntPtr h);}}';          Add-Type -TypeDefinition $sig;          function Get-Argv([string]$cl) {{ $n = 0;          $p = [ArgvW]::CommandLineToArgvW($cl, [ref]$n);          if ($p -eq [IntPtr]::Zero) {{ return $null }};          try {{ $a = New-Object 'string[]' $n;          for ($i = 0; $i -lt $n; $i++) {{          $q = [Runtime.InteropServices.Marshal]::ReadIntPtr($p, $i * [IntPtr]::Size);          $a[$i] = [Runtime.InteropServices.Marshal]::PtrToStringUni($q) }};          return $a }} finally {{ [void][ArgvW]::LocalFree($p) }} }};          function Norm-Exe([string]$p) {{          if (-not $p) {{ return '' }};          $p = $p -replace '/', '\\';          if ($p.StartsWith('\\\\?\\UNC\\', [StringComparison]::OrdinalIgnoreCase)) {{ return '\\\\' + $p.Substring(8) }};          if ($p.StartsWith('\\\\?\\', [StringComparison]::OrdinalIgnoreCase)) {{ return $p.Substring(4) }};          return $p }};          function Find-ProfileArg([string]$cl) {{          if (-not $cl) {{ return $null }};          $t = Get-Argv $cl;          if ($null -eq $t) {{ return '__argv__' }};          $t = @($t); $dir = $null;          for ($i = 1; $i -lt $t.Count; $i++) {{          if ($t[$i] -eq '--') {{ break }};          if ($t[$i] -and $t[$i].StartsWith('--user-data-dir=')) {{ $dir = $t[$i].Substring(16) }}          }};          if (-not $dir) {{ return $null }};          return (Norm-Exe $dir) }};          $d = Norm-Exe ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{b64}'))); $target = {pid}; $found = $false; $seen = $false; Get-CimInstance Win32_Process -Filter \"ProcessId = $target\" | ForEach-Object {{ if ($_.ProcessId -ne $target) {{ return }}; $seen = $true; $cl = $_.CommandLine; if (-not $cl) {{ $found = $true; Write-Output '__unclassified__'; return }}; $val = Find-ProfileArg $cl; if ($val -eq '__argv__') {{ $found = $true; Write-Output '__unclassified__'; return }}; if ($val -and ($val -ieq $d)) {{ $found = $true; $exe = $_.ExecutablePath; if ($exe) {{ Write-Output ($exe + '^' + $_.ProcessId) }} else {{ Write-Output ('__unverified__' + '^' + $_.ProcessId) }} }} }}; if (-not $seen) {{ Write-Output '__no_row__' }} elseif (-not $found) {{ Write-Output '__no_holders__' }} }} catch {{ Write-Output '__query_failed__' }}",
    );
    let output = run_powershell_bounded(&script, Duration::from_secs(8))?;
    if !output.status.success() {
        return Err("单 pid 归属核验异常退出".to_string());
    }
    let text =
        String::from_utf8(output.stdout).map_err(|_| "单 pid 归属核验输出编码错误".to_string())?;
    let stdout = text.trim().to_string();
    if stdout.is_empty() {
        return Err("单 pid 归属核验输出协议错误".to_string());
    }
    if stdout == "__query_failed__" || stdout == "__unclassified__" {
        // 命令行不可读 / 查询异常：无法排除，按待确认处理。
        return Err("单 pid 归属无法确认".to_string());
    }
    if stdout == "__no_row__" {
        // CIM 无行（R40-01）：进程行已消失 ≠ 明确不持有——按无法确认处理。
        return Err("单 pid 归属无法确认（进程行已消失）".to_string());
    }
    if stdout == "__no_holders__" {
        return Ok(None);
    }
    let Some((exe, pid_text)) = stdout.rsplit_once('^') else {
        return Err("单 pid 归属核验输出协议错误".to_string());
    };
    if exe.trim().is_empty() {
        return Err("单 pid 归属核验输出协议错误".to_string());
    }
    let parsed = pid_text
        .trim()
        .parse::<u32>()
        .map_err(|_| "单 pid 归属核验输出协议错误".to_string())?;
    if parsed == 0 {
        return Err("单 pid 归属核验输出协议错误".to_string());
    }
    // 回包 PID 必须 == 请求 PID（R41-01）：解析层统一契约——启动回退与关
    // 闭复核也用它（错配 = 协议破坏，按无法确认处理）。
    if parsed != pid {
        return Err("单 pid 归属回包 PID 错配".to_string());
    }
    Ok(Some((
        normalized_exe_identity(std::path::Path::new(exe)),
        parsed,
    )))
}

/// 锚定核验结果（R39-02，windows）：持有者 (映像, pid) + 句柄锚定的创建
/// 时间——类型别名（clippy type_complexity）。
#[cfg(windows)]
type AnchoredHolder = ((String, u32), i64);

/// 进程身份锚（R40-01，windows）：句柄存活期间 PID 不可复用——创建时间、
/// argv 核验、存活确认与连接行复查都绑定同一实例。
#[cfg(windows)]
struct ProcessAnchor {
    handle: *mut core::ffi::c_void,
    creation: i64,
}

#[cfg(windows)]
impl ProcessAnchor {
    fn open(pid: u32) -> Result<Self, String> {
        Self::find(pid)?.ok_or_else(|| "进程已退出，归属无法锚定".to_string())
    }

    fn find(pid: u32) -> Result<Option<Self>, String> {
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const ERROR_INVALID_PARAMETER: i32 = 87;
        #[link(name = "kernel32")]
        extern "system" {
            fn OpenProcess(
                desiredaccess: u32,
                inherithandle: i32,
                processid: u32,
            ) -> *mut core::ffi::c_void;
            fn GetProcessTimes(
                hprocess: *mut core::ffi::c_void,
                lpcreationtime: *mut i64,
                lpexittime: *mut i64,
                lpkerneltime: *mut i64,
                lpusertime: *mut i64,
            ) -> i32;
            fn CloseHandle(handle: isize) -> i32;
        }
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                if std::io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER) {
                    return Ok(None);
                }
                return Err("进程身份无法锚定（打开失败）".to_string());
            }
            let mut creation = 0i64;
            let mut exit_time = 0i64;
            let mut kernel = 0i64;
            let mut user = 0i64;
            let ok = GetProcessTimes(
                handle,
                &mut creation,
                &mut exit_time,
                &mut kernel,
                &mut user,
            );
            if ok == 0 {
                let _ = CloseHandle(handle as isize);
                return Err("进程创建时间不可读，归属无法锚定".to_string());
            }
            Ok(Some(ProcessAnchor { handle, creation }))
        }
    }

    /// 存活确认（R40-01）：句柄 signaled = 实例已退出（证据作废，按未决
    /// 处理，绝不据此判死）。
    fn still_alive(&self) -> bool {
        const WAIT_TIMEOUT: u32 = 0x0000_0102;
        #[link(name = "kernel32")]
        extern "system" {
            fn WaitForSingleObject(hhandle: *mut core::ffi::c_void, dwmilliseconds: u32) -> u32;
        }
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_TIMEOUT }
    }

    fn exited(&self) -> bool {
        const WAIT_OBJECT_0: u32 = 0;
        #[link(name = "kernel32")]
        extern "system" {
            fn WaitForSingleObject(hhandle: *mut core::ffi::c_void, dwmilliseconds: u32) -> u32;
        }
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_OBJECT_0 }
    }

    /// 锚定 argv 核验（R40-01）：句柄存活期间 PID 不可复用；回包 PID 必须
    /// 等于请求 PID（错配 = 协议破坏，按未决处理）。
    fn verify_argv(
        &self,
        pid: u32,
        profile_dir: &std::path::Path,
    ) -> Result<Option<(String, u32)>, String> {
        let outcome = verify_pid_holds_profile(pid, profile_dir)?;
        match outcome {
            Some((exe, echoed)) if echoed == pid => Ok(Some((exe, echoed))),
            Some(_) => Err("单 pid 归属回包 PID 错配".to_string()),
            None => Ok(None),
        }
    }
}

#[cfg(windows)]
impl Drop for ProcessAnchor {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        extern "system" {
            fn CloseHandle(handle: isize) -> i32;
        }
        unsafe {
            let _ = CloseHandle(self.handle as isize);
        }
    }
}

/// 锚定核验（R39-02/R40-01，windows）：`ProcessAnchor` 句柄把创建时间读
/// 取与 argv 核验绑定到同一实例（句柄存活期间 PID 不可复用）。
/// `Ok(Some((持有者, 创建时间)))` = 确认持有；`Ok(None)` = 确认不持有；
/// `Err` = 句柄不可得 / 创建时间不可读 / 实例已退出 / 查询失败（无法排除）。
#[cfg(windows)]
fn verify_pid_holds_profile_anchored(
    pid: u32,
    profile_dir: &std::path::Path,
) -> Result<Option<AnchoredHolder>, String> {
    let anchor = ProcessAnchor::open(pid)?;
    if !anchor.still_alive() {
        return Err("进程已退出，归属无法锚定".to_string());
    }
    let outcome = anchor.verify_argv(pid, profile_dir)?;
    // argv 返回后复查同一实例（R41-01/R42-01）：查询期间退出 = 证据作废
    //——无论命中与否（否认同样可能来自已退出实例的旧快照），都按未决处理。
    if !anchor.still_alive() {
        return Err("进程已退出，归属无法锚定".to_string());
    }
    match outcome {
        Some(holder) => Ok(Some((holder, anchor.creation))),
        None => Ok(None),
    }
}

/// 启动任务收尾：杀掉自己创建的 child，并清掉启动器交接后的分离进程。
/// `exes` 是**本次启动实际选中**的可执行身份（R27-04）。
fn kill_launched_child(mut child: std::process::Child, profile: &std::path::Path, exes: &[String]) {
    let _ = child.kill();
    let _ = child.wait();
    kill_orphans_holding_profile(profile, false, exes);
}

/// 把启动任务创建的 child 登记到进程级表（R24-02）：检查取消/关闭与登记在
/// 同一把 `HEADLESS_CHILD` 锁下完成——关闭流程不可能在两者之间漏掉它。
fn register_started_child(
    profile: &std::path::Path,
    closed: &std::sync::atomic::AtomicBool,
    cancel: &std::sync::atomic::AtomicBool,
    child: std::process::Child,
    port: u16,
    exes: &[String],
) -> Result<u16, String> {
    let mut guard = match HEADLESS_CHILD.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if closed.load(std::sync::atomic::Ordering::SeqCst)
        || cancel.load(std::sync::atomic::Ordering::SeqCst)
    {
        drop(guard);
        kill_launched_child(child, profile, exes);
        return Err("浏览器启动已取消".to_string());
    }
    guard.push((child, profile.to_path_buf()));
    Ok(port)
}

/// 只关闭**本 profile** 实例（R21-04）：验证码/登录窗口各自独立进程，
/// 关闭一个不得连带另一个。返回是否命中登记。
fn kill_headless_for_profile(profile: &std::path::Path, exes: &[String]) -> bool {
    let matched = {
        let mut guard = match HEADLESS_CHILD.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut matched = Vec::new();
        let mut index = 0;
        while index < guard.len() {
            if guard[index].1 == profile {
                matched.push(guard.remove(index));
            } else {
                index += 1;
            }
        }
        matched
    };
    let hit = !matched.is_empty();
    for (mut child, _) in matched {
        let _ = child.kill();
        let _ = child.wait();
    }
    kill_orphans_holding_profile(profile, false, exes);
    hit
}

/// 目录名 → 属主：非本产品前缀 → `None`（不碰）；无后缀旧版共享目录 →
/// `Some(None)`（必无主）；`-<pid>` 后缀 → `Some(Some(pid))`；其余怪异命名
/// （`-backup` 之类）不是我们的产物 → `None`。
fn classify_profile_dir(name: &str) -> Option<Option<u32>> {
    let rest = name.strip_prefix("rclaw-browser-profile")?;
    if rest.is_empty() {
        return Some(None);
    }
    let pid = rest.strip_prefix('-')?.parse::<u32>().ok()?;
    Some(Some(pid))
}

/// 清扫历史崩溃残留的无头浏览器与 profile 目录：profile 按进程 id 隔离后，
/// 崩溃实例的孤儿锁的是「死 pid」的目录，正常启动不会再撞锁，孤儿会无限
/// 积累。只清属主已死的目录（含无后缀旧版共享目录）；运行中实例的 profile
/// 属主存活，不受影响。目录枚举与 [`std::env::temp_dir`] 同源（不存在
/// $TEMP/$TMPDIR 分歧）；仅「按命令行找持有进程」借平台机制，匹配一律字面
/// 量+边界（无通配/正则，无注入面、无 -120 误中 -1200）。后台线程执行，
/// 静默失败（清扫只是卫生问题，不阻塞启动）。
fn sweep_stale_orphans() {
    let own_pid = std::process::id();
    let mut candidates: Vec<(std::path::PathBuf, Option<u32>)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        // 只认目录：同名普通文件不是浏览器 profile，绝不能进查杀/删除流程。
        let Ok(is_dir) = entry.file_type().map(|t| t.is_dir()) else {
            continue;
        };
        if !is_dir {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if let Some(owner) = classify_profile_dir(&name) {
            candidates.push((entry.path(), owner));
        }
    }
    if candidates.is_empty() {
        return;
    }
    #[cfg(windows)]
    {
        // 判活下沉进 PowerShell（Get-Process）；force=true 的条目跳过判活。
        // 清扫=连目录一起删（属主已死的残留）；候选身份（R27-03）也一并传入，
        // 身份无法确认时脚本保留目录。跨重启的持有者见证（R31-05）：目录内
        // `rclaw-holder.json` 记录的 pid 全部死亡才允许判 stale。
        let exes: Vec<String> = HeadlessChromiumTransport::candidate_exes()
            .iter()
            .map(|path| normalized_exe_identity(path))
            .collect();
        let list: Vec<serde_json::Value> = candidates
            .iter()
            .map(|(path, owner)| {
                let pending = holder_pending_record(path);
                let holder_pids = if pending {
                    // 待核验标记（R33-04/R41-02）：不再按「证据不足必保留」
                    // ——传**实际记录的 pid**，脚本在判 stale 后**跳过查杀**
                    //（R42-02）并做只读持有者扫描，仅在证明无持有者时清理
                    //（标记随目录一起删除）。
                    match read_holder_record(path) {
                        // 损坏 = 证据不足 → 保留目录（R32-06）：传必活 pid。
                        HolderRecord::Corrupt => vec![own_pid],
                        HolderRecord::Missing => Vec::new(),
                        HolderRecord::Pids(ref pids) => pids.clone(),
                    }
                } else {
                    match read_holder_record(path) {
                        // 损坏 = 证据不足 → 保留目录（R32-06）：传必活 pid。
                        HolderRecord::Corrupt => vec![own_pid],
                        HolderRecord::Missing => Vec::new(),
                        HolderRecord::Pids(ref pids) => pids.clone(),
                    }
                };
                json!({"path": path.to_string_lossy(), "owner": owner, "force": false, "remove": true, "exes": &exes, "holder_pids": holder_pids, "pending": pending})
            })
            .collect();
        windows_kill_and_remove(&list, own_pid);
    }
    #[cfg(not(windows))]
    {
        let stale: Vec<std::path::PathBuf> = candidates
            .into_iter()
            .filter(|(_path, owner)| match owner {
                None => true,
                Some(pid) => *pid != own_pid && !pid_alive(*pid),
            })
            .filter(|(path, _)| {
                // 待核验标记（R33-04/R41-02）：允许**只读退出复核**覆盖——
                // 旧见证 pid 全部退出且只读复核证明无持有者时进入删除（宿主
                // 崩溃遗留的标记不再永久保留目录）。
                if holder_pending_record(path) {
                    match read_holder_record(path) {
                        HolderRecord::Corrupt => return false,
                        HolderRecord::Pids(ref pids) => {
                            if pids.iter().any(|pid| pid_alive(*pid)) {
                                return false;
                            }
                        }
                        HolderRecord::Missing => {}
                    }
                    return !profile_still_held(std::slice::from_ref(path));
                }
                // 持有者见证（R31-05/R33-05）：只有「无见证」或「有效见证
                // 全部 pid 已退出」才进入清扫；损坏或仍有存活 pid 一律排除
                // ——存活/损坏条目进 stale 会把活着的共享浏览器连 profile
                // 一起杀掉。
                match read_holder_record(path) {
                    HolderRecord::Missing => true,
                    HolderRecord::Corrupt => false,
                    HolderRecord::Pids(pids) => !pids.iter().any(|pid| pid_alive(*pid)),
                }
            })
            .map(|(path, _)| path)
            .collect();
        if !stale.is_empty() {
            // R42-02：待核验条目**不发信号**（未登记持有者可能还活着）——
            // 只进删除前的只读复核；非 pending 条目才查杀。
            let (to_kill, to_remove): (Vec<std::path::PathBuf>, Vec<std::path::PathBuf>) = stale
                .into_iter()
                .partition(|path| !holder_pending_record(path));
            if !to_kill.is_empty() {
                kill_profile_holders(&to_kill);
            }
            // 查杀后用只读持有者扫描逐目录确认可删（R33-05/R41-02）：扫描失
            // 败或仍有持有者 → 保留目录，不进删除流程。
            for dir in to_kill.iter().chain(to_remove.iter()) {
                if profile_still_held(std::slice::from_ref(dir)) {
                    continue;
                }
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}

/// 读取 profile 目录内的跨重启持有者见证（R31-05/R32-06）：`rclaw-holder.json`
/// 的 pid 列表。`Missing` = 文件不存在（无证据）；`Corrupt` = 损坏/不可读
/// （证据不足 → 历史清扫保留目录）；`Pids` = 已确认的见证。
enum HolderRecord {
    Missing,
    Corrupt,
    Pids(Vec<u32>),
}

fn read_holder_record(profile_dir: &std::path::Path) -> HolderRecord {
    // 只有 NotFound 是「无见证」（R33-04）：权限/IO/无效 UTF-8 等读失败 =
    // 证据不足（Corrupt → 历史清扫保留目录），不能当空集合放行删除。
    let text = match std::fs::read_to_string(profile_dir.join("rclaw-holder.json")) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return HolderRecord::Missing;
        }
        Err(_) => return HolderRecord::Corrupt,
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return HolderRecord::Corrupt;
    };
    // 严格校验（R33-04）：`pids` 必须存在且为数组，每个元素必须是 0 < n
    // ≤ u32::MAX 的整数——缺字段/类型错/混入非数字/溢出 = Corrupt，不产出
    // 部分清单或空见证。
    let Some(items) = value.get("pids").and_then(serde_json::Value::as_array) else {
        return HolderRecord::Corrupt;
    };
    let mut pids = Vec::with_capacity(items.len());
    for item in items {
        let Some(number) = item.as_u64() else {
            return HolderRecord::Corrupt;
        };
        if number == 0 || number > u32::MAX as u64 {
            return HolderRecord::Corrupt;
        }
        pids.push(number as u32);
    }
    HolderRecord::Pids(pids)
}

/// 共享浏览器启动前落下的「待核验」标记（R33-04）：`rclaw-holder.json.pending`
/// 存在 = 完整持有者见证尚未发布——历史清扫按证据不足保留目录（此间宿主
/// 退出也不会把表外持有者连同 profile 一起删掉）。读取失败（非 NotFound）
/// 同样按待核验保留。
fn holder_pending_record(profile_dir: &std::path::Path) -> bool {
    match std::fs::metadata(profile_dir.join("rclaw-holder.json.pending")) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// 平台判活（unix）：kill -0 只探测信号权限，不实际发送；EPERM 同样证明
/// 进程存在（他人归属）。
#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// 精确开关实参匹配（R34-05）：`flag` 必须是一个**完整实参**——前随空白/
/// 行首，后随空白/引号/行尾。普通路径参数（备份工具把目录当普通参数）、
/// 路径后缀碰撞（profile-120 vs profile-1200）、嵌在另一开关值里的出现都
/// 不命中。
// 仅 macOS 路径使用（linux/android 走 /proc 参数数组精确匹配）。
#[cfg(target_os = "macos")]
fn has_flag_arg(text: &str, flag: &str) -> bool {
    let mut from = 0;
    while let Some(at) = text[from..].find(flag) {
        let start = from + at;
        let start_ok = start == 0 || text[..start].ends_with(' ');
        let end = start + flag.len();
        let end_ok = matches!(
            text[end..].chars().next(),
            None | Some(' ') | Some('"') | Some('\'')
        );
        if start_ok && end_ok {
            return true;
        }
        from += at + 1;
    }
    false
}

/// 候选浏览器的**原生**身份（R34-05/R35-06/R36-04）：unix 统一用
/// canonicalize 后的 `PathBuf`（原生分隔符、字节精确）——共享的
/// `normalized_exe_identity` 会把 `/` 换成反斜杠且对非 UTF-8 字节有损，
/// 不能用于 unix 查杀判定；macOS 的 `comm` 按原生子节比对。
#[cfg(not(windows))]
fn browser_candidate_identities() -> Vec<std::path::PathBuf> {
    HeadlessChromiumTransport::candidate_exes()
        .iter()
        .map(|path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
        .collect()
}

/// 同上，但按**原生字节**解析（R37-04，非 Windows）：槽位保持原始字节
///（不做有损解码），开关值与候选目录的 OsStr 字节比较——非法 UTF-8 与
/// 路径中真实存在的 U+FFFD 不再折叠成同一值。`--` 截止、末次覆盖、跳
/// argv[0] 语义与字符串版一致。
#[cfg(not(windows))]
fn effective_profile_dir_arg_bytes<'a>(
    dirs: &[std::path::PathBuf],
    slots: &[&'a [u8]],
) -> Option<&'a [u8]> {
    use std::os::unix::ffi::OsStrExt as _;
    // 末次覆盖（R38-06）：`--` 前**最后一次**出现的开关值才有效——包括空
    // 值。此前实现只在命中候选目录时更新 found，遇到后一个不匹配的值不会
    // 清掉前一次匹配（先指定目标目录再指定另一目录会被误判持有）。
    let mut last: Option<&[u8]> = None;
    for slot in slots.iter().skip(1) {
        if *slot == b"--" {
            break;
        }
        if let Some(value) = slot.strip_prefix(b"--user-data-dir=") {
            last = Some(value);
        }
    }
    last.filter(|value| dirs.iter().any(|dir| *value == dir.as_os_str().as_bytes()))
}

/// 目录当前是否仍被浏览器进程持有（非 Windows；R31-08/R34-05/R34-10）：
/// /proc（linux/android）或 ps（macos）扫描，只读不杀。持有者判定收紧为
/// **精确 `--user-data-dir=<dir>` 实参**（R34-05）：普通路径参数、路径后缀
/// 碰撞（备份工具）不构成持有，不拦删除。命令行/argv/枚举不可读 = 无法
/// 证明退出 → 保留目录。
#[cfg(not(windows))]
fn profile_still_held(dirs: &[std::path::PathBuf]) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let entries = match std::fs::read_dir("/proc") {
            Ok(entries) => entries,
            Err(_) => return true,
        };
        // 逐项枚举错误也传播（R32-08）：部分枚举不算「完整扫描」。
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => return true,
            };
            let Some(pid) = entry
                .file_name()
                .into_string()
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            if pid == std::process::id() {
                continue;
            }
            // argv 必须可按参数数组读取：读失败 = 无法证明退出。
            let Ok(cmd) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
                return true;
            };
            if cmd.is_empty() {
                // 内核线程没有用户态参数：不构成持有者。
                continue;
            }
            // 原生字节 argv（R36-04）：保留空槽位，仅去掉记录结尾分隔符。
            let mut slots: Vec<&[u8]> = cmd.split(|b| *b == 0).collect();
            if slots.last().is_some_and(|slot| slot.is_empty()) {
                slots.pop();
            }
            // 有效开关判定（R34-05/R35-04）：与查杀共用同一语义。
            let held = dirs.iter().any(|d| {
                effective_profile_dir_arg_bytes(std::slice::from_ref(d), &slots).is_some()
            });
            if !held {
                continue;
            }
            // 有有效 profile 开关（R35-03）：带该开关的进程无法确认「不是
            // 本浏览器」（包装启动器交接后的表外浏览器、自定义映像都可能）
            // → 删除复核按待确认处理，保留目录。查杀仍只用已核验映像。
            return true;
        }
        false
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let mut ps = std::process::Command::new("ps");
        // -ww：不限行宽（R33-09）——被截断的命令行会漏掉 profile 实参匹配，
        // 把活着的持有者误判成已退出。
        ps.args(["-axww", "-o", "pid=,command="]);
        ps.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let spawn_guard = crate::env_guard::spawn_read_guard();
        crate::env_guard::scrub_std_command(&mut ps);
        let child_result = ps.spawn();
        drop(spawn_guard);
        let Ok(child) = child_result else {
            return true;
        };
        // 记录本次采集子进程的身份（R41-05）：wait_with_output 已回收它，
        // 快照里这条记录不再进入原生复核（否则必然查不到帧而误保留）。
        let ps_pid = child.id();
        let Ok(output) = child.wait_with_output() else {
            return true;
        };
        // ps 异常退出或空输出 = 无法证明退出（R32-08）。
        if !output.status.success() || output.stdout.is_empty() {
            return true;
        }
        // 严格 UTF-8 + 末行必须有换行终止（R34-10）：ps 的完整快照每行都以
        // 换行结束；半截末行/损坏编码 = 无法证明完整枚举 → 保留。
        let Ok(text) = String::from_utf8(output.stdout) else {
            return true;
        };
        if !text.ends_with('\n') {
            return true;
        }
        let mut valid_records = 0usize;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            // 每条记录都必须完整（R33-09/R34-10）：PID 可解析且命令列非空。
            let Some((pid_text, command)) = line.split_once(' ') else {
                return true;
            };
            let Ok(pid) = pid_text.trim().parse::<u32>() else {
                return true;
            };
            let command = command.trim_start();
            if command.is_empty() {
                return true;
            }
            valid_records += 1;
            if pid == std::process::id() || pid == ps_pid {
                // 跳过宿主自身与**本次采集器**（R41-05）。
                continue;
            }
            // R40-07/R41-05：删除门用 **PID 枚举驱动**的原生参数复核——ps
            // 显示文本可能只显示映像名/省略参数（缺字面量不构成排除证据），
            // 每个候选 pid 都走 KERN_PROCARGS2。argv 的末次有效开关值命中
            // 候选目录字节 = 持有（只读方向不要求映像可验——保守保留）；
            // 原生帧不可得分两种：**已退出**（快照与复核之间的间隙，不构成
            // 持有，继续扫描）与**仍存活不可读**（无法排除 → 保留目录）。
            let Some((_, argv)) = macos_pid_argv(pid) else {
                if pid_alive(pid) {
                    return true;
                }
                continue;
            };
            let slots: Vec<&[u8]> = argv.iter().map(|item| item.as_bytes()).collect();
            if dirs
                .iter()
                .any(|d| effective_profile_dir_arg_bytes(std::slice::from_ref(d), &slots).is_some())
            {
                return true;
            }
        }
        if valid_records == 0 {
            // 零有效记录（全空白/全畸形快照）：无法证明退出。
            return true;
        }
        false
    }
}

/// 杀掉持有本 profile 目录的浏览器进程（不含本进程；R34-05）：只对「精确
/// `--user-data-dir=<dir>` 实参 + 候选浏览器映像（/proc/<pid>/exe 可读且
/// 命中候选）」发信号——备份工具等把目录当普通参数的进程绝不误杀。
#[cfg(any(target_os = "linux", target_os = "android"))]
fn kill_profile_holders(dirs: &[std::path::PathBuf]) {
    let candidates = browser_candidate_identities();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .into_string()
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let Ok(cmd) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        if cmd.is_empty() {
            continue; // 内核线程：无用户态参数
        }
        // 原生字节 argv（R36-04）：按 NUL 切分并**保留空槽位**（空 argv[0]
        // 不再让 skip(1) 吞掉第一个开关），仅去掉记录结尾的分隔符；每个实
        // 参单独做有损解码（我们的启动实参都是 UTF-8，外来的怪字节解码后
        // 不可能等于我们的开关值）。
        let mut slots: Vec<&[u8]> = cmd.split(|b| *b == 0).collect();
        if slots.last().is_some_and(|slot| slot.is_empty()) {
            slots.pop();
        }
        // 有效开关判定（R35-04/R36-04）：与 Windows 判活同语义（跳 argv[0]、
        // `--` 截止、末次覆盖）；argv[0] / `--` 后位置参数 / 被覆盖的旧开关
        // 不命中。
        let held = dirs
            .iter()
            .any(|d| effective_profile_dir_arg_bytes(std::slice::from_ref(d), &slots).is_some());
        if !held {
            continue;
        }
        // 映像可读且是候选浏览器才发信号（R34-05/R35-04/R36-04）：按**原生
        // PathBuf**（canonicalize、字节精确）比较。
        let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
            continue;
        };
        let identity = std::fs::canonicalize(&exe).unwrap_or_else(|_| exe.clone());
        if !candidates.iter().any(|c| c == &identity) {
            continue;
        }
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

/// macOS 没有 /proc：用 ps 拉全量命令行（R34-05/R35-06）：快照检查与只读
/// 扫描同一套（成功退出 + 严格 UTF-8 + 末行换行终止 + 逐条完整校验）；
/// 只对「精确 `--user-data-dir=<dir>` 实参」的进程发信号，且发信号前**逐
/// pid** 查实际可执行路径（`ps -p <pid> -ww -o comm=`），按 macOS 原生路径
/// **精确等于**候选才发信号——前缀共享的 Helper 进程、argv[0] 异形路径、
/// 备份工具等普通路径参数绝不误杀。
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn kill_profile_holders(dirs: &[std::path::PathBuf]) {
    let mut ps = std::process::Command::new("ps");
    // 与只读扫描同宽（R33-09）：两边都拿全宽命令行，判定口径一致。
    ps.args(["-axww", "-o", "pid=,command="]);
    // spawn() 不像 output() 那样自动接管管道：显式 piped，wait_with_output 才有内容。
    ps.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let spawn_guard = crate::env_guard::spawn_read_guard();
    crate::env_guard::scrub_std_command(&mut ps);
    let child_result = ps.spawn();
    drop(spawn_guard);
    let Ok(child) = child_result else {
        return;
    };
    let Ok(output) = child.wait_with_output() else {
        return;
    };
    // 与只读扫描同一套快照完整性检查（R35-06）：失败/空/损坏编码/半截末行
    // = 无法证明完整枚举，整趟放弃（不发任何信号）。
    if !output.status.success() || output.stdout.is_empty() {
        return;
    }
    let Ok(text) = String::from_utf8(output.stdout) else {
        return;
    };
    if !text.ends_with('\n') {
        return;
    }
    let mut held_pids: Vec<u32> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((pid_text, command)) = line.split_once(' ') else {
            return; // 畸形记录：快照不可信，放弃整趟查杀
        };
        let Ok(pid) = pid_text.trim().parse::<u32>() else {
            return;
        };
        let command = command.trim_start();
        if command.is_empty() {
            return;
        }
        if pid == std::process::id() {
            continue;
        }
        // 候选预筛只做**超集**（R38-02）：ps 文本是有损的（非 UTF-8 目录
        // /字节会变形，精确判定会漏掉对应 PID），精确判定交给逐 pid 的
        // KERN_PROCARGS2 字节核对——命令行含 `--user-data-dir=` 前缀就保留。
        if command.contains("--user-data-dir=") {
            held_pids.push(pid);
        }
    }
    // 发信号前逐 pid 读**原生**可执行路径与原始 argv（R35-06/R36-05/R38-02）：
    // ps 显示文本满足不了「单一实参内含开关样文本 / `--` 后位置参数 / 被
    // 覆盖的旧开关」的判定——KERN_PROCARGS2 给出真实的 exec_path 与 argv
    // 数组；映像两侧按同一原生路径规则处理（exec_path 是调用时的原始路径，
    // 先 canonicalize 再与同样 canonicalize 的候选比较，读失败退回原始
    // 字节），开关取值按有效实参语义（跳 argv[0]、`--` 截止、末次覆盖）
    // 字节比对；任一项取不到可信信息 → 保留。
    let candidates = browser_candidate_identities();
    use std::os::unix::ffi::OsStrExt as _;
    for pid in held_pids {
        let Some((exec_path, argv)) = macos_pid_argv(pid) else {
            continue; // 原始 argv 不可得：无法可信判定，不发信号
        };
        // 回退显式构造 PathBuf（R39-01）：canonicalize 返回 PathBuf，闭包
        // 也必须返回同类型——OsString 回退会阻断 macOS 目标编译。
        let exec_norm = std::fs::canonicalize(&exec_path)
            .unwrap_or_else(|_| std::path::PathBuf::from(exec_path));
        if !candidates
            .iter()
            .any(|c| c.as_os_str().as_bytes() == exec_norm.as_os_str().as_bytes())
        {
            continue; // 映像不是候选（含 Helper 等前缀共享进程）
        }
        let slots: Vec<&[u8]> = argv.iter().map(|item| item.as_bytes()).collect();
        let held = dirs
            .iter()
            .any(|d| effective_profile_dir_arg_bytes(std::slice::from_ref(d), &slots).is_some());
        if !held {
            continue;
        }
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

/// 单 pid 的**原始**可执行路径与 argv（macOS，R36-05/R38-02）：
/// `sysctl(KERN_PROCARGS2)`——缓冲区布局为 `argc(int32)` + exec_path
/// （NUL 结尾）+ **对齐到 4 字节边界**的填充 NUL + `argv[0..argc]`（各
/// NUL 结尾）。MIB 传**全长度**（R38-02：此前传 2，PID 没进内核）；返回
/// OsString（字节精确，不做有损解码）。对齐规则：exec_path 的 NUL 之后
/// 只跳到下一个 4 字节边界（填充必须全是 NUL 且不出界）；到达边界后不再
/// 吞 NUL（空 argv[0] 得以保留）——边界前的非 NUL 或中途越界 = 帧不可信
/// → None。
#[cfg(target_os = "macos")]
fn macos_pid_argv(pid: u32) -> Option<(std::ffi::OsString, Vec<std::ffi::OsString>)> {
    use std::os::unix::ffi::OsStringExt as _;
    const CTL_KERN: libc::c_int = 1;
    const KERN_PROCARGS2: libc::c_int = 49;
    let mut mib = [CTL_KERN, KERN_PROCARGS2, pid as libc::c_int];
    let mut size: libc::size_t = 0;
    unsafe {
        // 两次调用都传 mib.len()（R38-02）：len=2 会漏掉 PID 项。
        if libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
        let mut buf = vec![0u8; size];
        if libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
        buf.truncate(size);
        if buf.len() < 5 {
            return None;
        }
        let argc = i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
        if argc <= 0 {
            return None;
        }
        let mut pos = 4usize;
        let exe_start = pos;
        while pos < buf.len() && buf[pos] != 0 {
            pos += 1;
        }
        if pos >= buf.len() {
            return None;
        }
        let exec_path = std::ffi::OsString::from_vec(buf[exe_start..pos].to_vec());
        pos += 1; // exec_path 的 NUL
                  // 对齐填充（R38-02）：只跳到下一个 4 字节边界，期间必须全是 NUL；
                  // 到边界后停止（空 argv[0] 是合法槽位，不能当填充吞掉）。
        while pos < buf.len() && pos % 4 != 0 {
            if buf[pos] != 0 {
                return None; // 帧不可信：填充区出现非 NUL
            }
            pos += 1;
        }
        if pos >= buf.len() {
            return None;
        }
        let mut argv = Vec::with_capacity(argc as usize);
        for _ in 0..argc {
            let start = pos;
            while pos < buf.len() && buf[pos] != 0 {
                pos += 1;
            }
            if pos >= buf.len() {
                return None;
            }
            argv.push(std::ffi::OsString::from_vec(buf[start..pos].to_vec()));
            pos += 1;
        }
        Some((exec_path, argv))
    }
}

/// 单 pid 的实际可执行路径（macOS，R35-06）：`ps -p <pid> -ww -o comm=`；
/// 失败/非零退出/损坏编码/空输出 → None（身份无法确认）。
#[cfg(target_os = "macos")]
fn ps_comm_macos(pid: u32) -> Option<String> {
    let mut ps = std::process::Command::new("ps");
    ps.args(["-p", &pid.to_string(), "-ww", "-o", "comm="]);
    ps.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let spawn_guard = crate::env_guard::spawn_read_guard();
    crate::env_guard::scrub_std_command(&mut ps);
    let child_result = ps.spawn();
    drop(spawn_guard);
    let Ok(child) = child_result else {
        return None;
    };
    let Ok(output) = child.wait_with_output() else {
        return None;
    };
    if !output.status.success() {
        return None;
    }
    let Ok(text) = String::from_utf8(output.stdout) else {
        return None;
    };
    let line = text.lines().next()?.trim().to_string();
    if line.is_empty() {
        return None;
    }
    Some(line)
}

/// Windows 查杀/删除执行器：条目清单经 base64+JSON 传入（无引号注入面）。
/// 每条 `{path, owner, force, exes}`：owner 为 null 或 force，或属主进程已死
/// （Get-Process 判活）时——按候选可执行身份 + 完整 `--user-data-dir` 实参
/// （Windows argv 解析，R27-03）杀持有者；`Remove-Item -LiteralPath` 删目录
/// （不展开通配）；候选进程身份/命令行无法确认时保留目录（R27-03）。
#[cfg(windows)]
fn windows_kill_and_remove(entries: &[serde_json::Value], own_pid: u32) {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(
        serde_json::to_string(entries)
            .unwrap_or_default()
            .as_bytes(),
    );
    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         $sig = 'using System;using System.Runtime.InteropServices;public class ArgvW{{ \
         [System.Runtime.InteropServices.DllImport(\"shell32.dll\", SetLastError=true)] \
         public static extern IntPtr CommandLineToArgvW([System.Runtime.InteropServices.MarshalAs(System.Runtime.InteropServices.UnmanagedType.LPWStr)] string cmd, out int argc); \
         [System.Runtime.InteropServices.DllImport(\"kernel32.dll\")] \
         public static extern IntPtr LocalFree(IntPtr h);}}'; \
         Add-Type -TypeDefinition $sig; \
         function Get-Argv([string]$cl) {{ $n = 0; \
         $p = [ArgvW]::CommandLineToArgvW($cl, [ref]$n); \
         if ($p -eq [IntPtr]::Zero) {{ return $null }}; \
         try {{ $a = New-Object 'string[]' $n; \
         for ($i = 0; $i -lt $n; $i++) {{ \
         $q = [Runtime.InteropServices.Marshal]::ReadIntPtr($p, $i * [IntPtr]::Size); \
         $a[$i] = [Runtime.InteropServices.Marshal]::PtrToStringUni($q) }}; \
         return $a }} finally {{ [void][ArgvW]::LocalFree($p) }} }}; \
         function Norm-Exe([string]$p) {{ \
         if (-not $p) {{ return '' }}; \
         $p = $p -replace '/', '\\'; \
         if ($p.StartsWith('\\\\?\\UNC\\', [StringComparison]::OrdinalIgnoreCase)) {{ return '\\\\' + $p.Substring(8) }}; \
         if ($p.StartsWith('\\\\?\\', [StringComparison]::OrdinalIgnoreCase)) {{ return $p.Substring(4) }}; \
         return $p }}; \
         function Find-ProfileArg([string]$cl) {{ \
         if (-not $cl) {{ return $null }}; \
         $t = Get-Argv $cl; \
         if ($null -eq $t) {{ return '__argv__' }}; \
         $t = @($t); $dir = $null; \
         for ($i = 1; $i -lt $t.Count; $i++) {{ \
         if ($t[$i] -eq '--') {{ break }}; \
         if ($t[$i] -and $t[$i].StartsWith('--user-data-dir=')) {{ $dir = $t[$i].Substring(16) }} \
         }}; \
         if (-not $dir) {{ return $null }}; \
         return (Norm-Exe $dir) }}; \
         $own = {own}; \
         $entries = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{b64}')) | \
         ConvertFrom-Json; foreach ($e in $entries) {{ \
         $stale = $false; \
         $holderPids = @(); if ($e.holder_pids) {{ $holderPids = @($e.holder_pids) }}; \
         if ($null -eq $e.owner -or $e.force) {{ $stale = $true }} \
         elseif (([int]$e.owner -ne $own) -and (-not (Get-Process -Id ([int]$e.owner) -ErrorAction SilentlyContinue))) {{ $stale = $true }} \
         if ($stale -and -not $e.force) {{ \
         foreach ($hp in $holderPids) {{ \
         if (Get-Process -Id ([int]$hp) -ErrorAction SilentlyContinue) {{ $stale = $false; break }} \
         }} }} \
         if ($stale) {{ \
         $d = Norm-Exe $e.path; \
         $exes = @(); if ($e.exes) {{ $exes = @($e.exes) }}; \
         $names = @(); foreach ($x in $exes) {{ $names += [IO.Path]::GetFileName($x) }}; \
         $blind = $false; \
         # R42-02：pending=跳过查杀（未登记持有者可能还活着）——只
         # 进删除前的只读扫描。
         if (-not $e.pending) {{ \
         try {{ \
         Get-CimInstance Win32_Process | \
         ForEach-Object {{ $cl = $_.CommandLine; $exe = Norm-Exe $_.ExecutablePath; \
         $confirmed = ($exe -and ($exes -contains $exe)); \
         $maybe = ((-not $confirmed) -and (-not $exe) -and $_.Name -and ($names -contains $_.Name)); \
         if (($confirmed -or $maybe) -and -not $cl) {{ $blind = $true }}; \
         if ($cl -and $confirmed) {{ \
         $val = Find-ProfileArg $cl; \
         if ($val -eq '__argv__') {{ $blind = $true }} \
         elseif ($val -and ($val -ieq $d)) {{ Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }} \
         }} }} \
         }} catch {{ $blind = $true }} }}; \
         if ($e.remove) {{ \
         $holders = $false; \
         try {{ \
         Get-CimInstance Win32_Process | \
         ForEach-Object {{ if ($holders) {{ return }}; $cl = $_.CommandLine; $exe = Norm-Exe $_.ExecutablePath; \
         $confirmed = ($exe -and ($exes -contains $exe)); \
         $maybe = ((-not $confirmed) -and (-not $exe) -and $_.Name -and ($names -contains $_.Name)); \
         if ($maybe) {{ $holders = $true; return }}; \
         if (($confirmed) -and -not $cl) {{ $holders = $true; return }}; \
         if (-not $cl) {{ return }}; \
         $val = Find-ProfileArg $cl; \
         if ($val -eq '__argv__') {{ if ($confirmed) {{ $holders = $true }} }} \
         elseif ($val -and ($val -ieq $d)) {{ $holders = $true }} \
         }} \
         }} catch {{ $holders = $true }}; \
         if (-not $blind -and -not $holders) {{ Remove-Item -LiteralPath $e.path -Recurse -Force -ErrorAction SilentlyContinue }} \
         }} }} }}",
        own = own_pid
    );
    // CREATE_NO_WINDOW：不闪控制台。脚本经 stdin 传入（`-Command -`）：
    // -Command 参数受 32767 字符进程命令行上限约束，目录积累多了会被截断
    // 静默失效；stdin 无此限制。执行受截止约束（R32-09）：超时按未确认处理。
    let _ = run_powershell_bounded(&script, Duration::from_secs(15));
}

/// 清扫只跑一次（进程生命周期内一次即可）。
static SWEEP_ONCE: std::sync::Once = std::sync::Once::new();

/// 杀掉命令行里引用了本 profile 目录的【无头】浏览器实例。`remove` 决定是否
/// 连目录一起删：profile 重置前的清场 = true；正常关闭/重连 = false——关闭
/// 路径删 profile 会把养好的 Cookie/登录态一起抹掉（风控信誉清零）。
fn kill_orphans_holding_profile(profile_dir: &std::path::Path, remove: bool, exes: &[String]) {
    #[cfg(windows)]
    {
        let list = vec![json!({
            "path": profile_dir.to_string_lossy(),
            "owner": null,
            "force": true,
            "remove": remove,
            "exes": exes,
        })];
        windows_kill_and_remove(&list, std::process::id());
    }
    #[cfg(not(windows))]
    {
        // 非 Windows 的查杀只杀不删；需要删目录由调用方自行 remove_dir_all。
        let _ = (remove, exes);
        kill_profile_holders(std::slice::from_ref(&profile_dir.to_path_buf()));
    }
}

/// 该 profile 目录当前是否仍被浏览器进程持有（R22-02/R23-03 退出见证）。
///
/// 三态：查询失败/输出不可解析 → `Unknown`（绝不能当「已退出」）。
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
enum ProfileLiveness {
    Dead,
    Alive,
    Unknown,
}

#[cfg(windows)]
fn headless_profile_liveness(profile_dir: &std::path::Path, exes: &[String]) -> ProfileLiveness {
    use base64::Engine as _;
    let b64 =
        base64::engine::general_purpose::STANDARD.encode(profile_dir.to_string_lossy().as_bytes());
    // 不按固定进程名过滤（R23-03）：RCLAW_BROWSER_EXE 可能是其它 Chromium 分支；
    // 候选身份由调用方给出（启动登记的实际选择 + 完整候选清单，R28-07）。
    let exes_json = serde_json::to_string(exes).unwrap_or_else(|_| "[]".to_string());
    let exes_b64 = base64::engine::general_purpose::STANDARD.encode(exes_json.as_bytes());
    // 只认有效的 `--user-data-dir=<profile>` 开关（共享 argv 解析，R27-03/R28-06：
    // 跳过程序名与 `--` 终止符、重复开关取最后一个）；候选进程的命令行/argv/
    // 映像身份不可用时输出 unknown，绝不按 Dead 放槽（R25-05/R28-06）。
    let script = format!(
        "$ErrorActionPreference = 'Stop'; try {{ \
         $sig = 'using System;using System.Runtime.InteropServices;public class ArgvW{{ \
         [System.Runtime.InteropServices.DllImport(\"shell32.dll\", SetLastError=true)] \
         public static extern IntPtr CommandLineToArgvW([System.Runtime.InteropServices.MarshalAs(System.Runtime.InteropServices.UnmanagedType.LPWStr)] string cmd, out int argc); \
         [System.Runtime.InteropServices.DllImport(\"kernel32.dll\")] \
         public static extern IntPtr LocalFree(IntPtr h);}}'; \
         Add-Type -TypeDefinition $sig; \
         function Get-Argv([string]$cl) {{ $n = 0; \
         $p = [ArgvW]::CommandLineToArgvW($cl, [ref]$n); \
         if ($p -eq [IntPtr]::Zero) {{ return $null }}; \
         try {{ $a = New-Object 'string[]' $n; \
         for ($i = 0; $i -lt $n; $i++) {{ \
         $q = [Runtime.InteropServices.Marshal]::ReadIntPtr($p, $i * [IntPtr]::Size); \
         $a[$i] = [Runtime.InteropServices.Marshal]::PtrToStringUni($q) }}; \
         return $a }} finally {{ [void][ArgvW]::LocalFree($p) }} }}; \
         function Norm-Exe([string]$p) {{ \
         if (-not $p) {{ return '' }}; \
         $p = $p -replace '/', '\\'; \
         if ($p.StartsWith('\\\\?\\UNC\\', [StringComparison]::OrdinalIgnoreCase)) {{ return '\\\\' + $p.Substring(8) }}; \
         if ($p.StartsWith('\\\\?\\', [StringComparison]::OrdinalIgnoreCase)) {{ return $p.Substring(4) }}; \
         return $p }}; \
         function Find-ProfileArg([string]$cl) {{ \
         if (-not $cl) {{ return $null }}; \
         $t = Get-Argv $cl; \
         if ($null -eq $t) {{ return '__argv__' }}; \
         $t = @($t); $dir = $null; \
         for ($i = 1; $i -lt $t.Count; $i++) {{ \
         if ($t[$i] -eq '--') {{ break }}; \
         if ($t[$i] -and $t[$i].StartsWith('--user-data-dir=')) {{ $dir = $t[$i].Substring(16) }} \
         }}; \
         if (-not $dir) {{ return $null }}; \
         return (Norm-Exe $dir) }}; \
         $d = Norm-Exe ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{b64}'))); \
         $exes = ConvertFrom-Json -InputObject ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{exes_b64}'))); \
         $names = @(); foreach ($x in $exes) {{ $names += [IO.Path]::GetFileName($x) }}; \
         $hit = 0; $unknown = 0; \
         Get-CimInstance Win32_Process | ForEach-Object {{ \
         $cl = $_.CommandLine; \
         $exe = Norm-Exe $_.ExecutablePath; \
         $isCandidate = ($exe -and ($exes -contains $exe)) -or ((-not $exe) -and $_.Name -and ($names -contains $_.Name)); \
         if ($isCandidate -and -not $cl) {{ $unknown = 1 }}; \
         if ($cl) {{ \
         $val = Find-ProfileArg $cl; \
         if ($val -eq '__argv__') {{ if ($isCandidate) {{ $unknown = 1 }} }} \
         elseif ($val -and ($val -ieq $d)) {{ $hit = 1 }} \
         }} }}; \
         if ($hit -eq 1) {{ Write-Output '1' }} elseif ($unknown -eq 1) {{ Write-Output 'unknown' }} else {{ Write-Output '0' }} \
         }} catch {{ Write-Output 'unknown' }}",
    );
    // 执行受截止约束（R32-09）：超时/失败一律 Unknown（绝不按 Dead 放槽）。
    let Ok(output) = run_powershell_bounded(&script, Duration::from_secs(10)) else {
        return ProfileLiveness::Unknown;
    };
    if !output.status.success() {
        return ProfileLiveness::Unknown;
    }
    match String::from_utf8_lossy(&output.stdout).trim() {
        "0" => ProfileLiveness::Dead,
        "1" => ProfileLiveness::Alive,
        _ => ProfileLiveness::Unknown,
    }
}

#[cfg(not(windows))]
fn headless_profile_liveness(_profile_dir: &std::path::Path, _exes: &[String]) -> ProfileLiveness {
    // 非 Windows 无法可靠枚举命令行持有者：按「未能确认退出」处理。
    ProfileLiveness::Unknown
}

impl HeadlessChromiumTransport {
    pub fn new(screenshot_dir: impl Into<std::path::PathBuf>) -> Self {
        HeadlessChromiumTransport {
            inner: AsyncMutex::new(None),
            screenshot_dir: screenshot_dir.into(),
            // 按进程隔离：两个应用实例各用各的 profile，不互相抢锁（崩溃残留的
            // 孤儿由 kill_orphans_holding_profile 按各自目录特征清杀）。
            profile_dir: std::env::temp_dir()
                .join(format!("rclaw-browser-profile-{}", std::process::id())),
            visible: std::sync::atomic::AtomicBool::new(false),
            closed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            permanent: false,
            bind_login_page: false,
            #[cfg(windows)]
            chosen_exe: std::sync::Mutex::new(None),
            #[cfg(windows)]
            holder_exes: std::sync::Mutex::new(Vec::new()),
            #[cfg(windows)]
            holder_pids: std::sync::Mutex::new(Vec::new()),
            #[cfg(windows)]
            devtools_port: std::sync::Mutex::new(None),
            #[cfg(windows)]
            listener_pids: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// 指定独立 profile 的实例（登录窗口等需要与 agent 浏览器隔离的场景）。
    pub fn with_profile(
        screenshot_dir: impl Into<std::path::PathBuf>,
        profile_dir: impl Into<std::path::PathBuf>,
    ) -> Self {
        HeadlessChromiumTransport {
            inner: AsyncMutex::new(None),
            screenshot_dir: screenshot_dir.into(),
            profile_dir: profile_dir.into(),
            visible: std::sync::atomic::AtomicBool::new(false),
            closed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            permanent: true,
            bind_login_page: false,
            #[cfg(windows)]
            chosen_exe: std::sync::Mutex::new(None),
            #[cfg(windows)]
            holder_exes: std::sync::Mutex::new(Vec::new()),
            #[cfg(windows)]
            holder_pids: std::sync::Mutex::new(Vec::new()),
            #[cfg(windows)]
            devtools_port: std::sync::Mutex::new(None),
            #[cfg(windows)]
            listener_pids: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub fn for_login(profile_dir: std::path::PathBuf) -> Self {
        let mut transport = Self::with_profile(profile_dir.clone(), profile_dir);
        transport.bind_login_page = true;
        transport.set_visible(true);
        transport
    }

    /// 查杀/判活的候选身份（R27-04/R28-07/R30-06）：启动登记的实际选择 + 完整
    /// 候选清单 + **端口就绪时核验到的实际持有者映像**——启动器交接后的分离
    /// 进程可能是候选表外的自定义映像，只按前两者匹配会漏掉持有者。
    fn exe_identities(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        #[cfg(windows)]
        {
            if let Ok(guard) = self.chosen_exe.lock() {
                if let Some(exe) = guard.as_ref() {
                    if !out.contains(exe) {
                        out.push(exe.clone());
                    }
                }
            }
            if let Ok(guard) = self.holder_exes.lock() {
                for exe in guard.iter() {
                    if !out.contains(exe) {
                        out.push(exe.clone());
                    }
                }
            }
        }
        for path in HeadlessChromiumTransport::candidate_exes() {
            let identity = normalized_exe_identity(&path);
            if !out.contains(&identity) {
                out.push(identity);
            }
        }
        out
    }

    /// 登记一次核验结果（R31-03/R31-05/R33-03/R33-06）：进程级表**按 profile
    /// 合并**（单次快照遗漏不移除旧身份，退出钩子仍能用旧身份回收暂时不可
    /// 见的持有者）+ profile 内 holder.json（跨重启见证，含 pid；pid 复用由
    /// 历史清扫的 argv 复核兜底）。`__unverified__` 占位（只有 pid 可证，
    /// R33-03）不进映像名单——它不可能匹配真实路径，进了只会稀释身份集；
    /// pid 登记与跨重启见证照常生效。
    #[cfg(windows)]
    fn record_holders(
        &self,
        profile_dir: &std::path::Path,
        holders: &[(String, u32)],
        evidence_complete: bool,
    ) {
        if let Ok(mut guard) = self.holder_exes.lock() {
            for (exe, _) in holders {
                if exe == "__unverified__" {
                    continue;
                }
                if !guard.contains(exe) {
                    guard.push(exe.clone());
                }
            }
        }
        if let Ok(mut guard) = self.holder_pids.lock() {
            for (_, pid) in holders {
                if !guard.contains(pid) {
                    guard.push(*pid);
                }
            }
        }
        if let Ok(mut registry) = HEADLESS_HOLDERS.lock() {
            let entry = registry.entry(profile_dir.to_path_buf()).or_default();
            for (exe, pid) in holders {
                if !entry
                    .iter()
                    .any(|(known, known_pid)| known == exe && known_pid == pid)
                {
                    entry.push((exe.clone(), *pid));
                }
            }
        }
        // 跨重启见证（R31-05/R32-06/R34-04）：合并文件里已有的 pid +
        // **全局表里已保留的 pid**（此前发布失败而内存登记仍在的持有者不再
        // 丢证据）+ 本次核验的 pid；同目录临时文件写完原子替换；写失败不
        // 影响内存登记。
        let record_path = profile_dir.join("rclaw-holder.json");
        let old_record = read_holder_record(profile_dir);
        let mut merged: Vec<u32> = match &old_record {
            HolderRecord::Pids(pids) => pids.clone(),
            HolderRecord::Corrupt | HolderRecord::Missing => Vec::new(),
        };
        {
            let registry = match HEADLESS_HOLDERS.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(known) = registry.get(profile_dir) {
                for (_, pid) in known {
                    if !merged.contains(pid) {
                        merged.push(*pid);
                    }
                }
            }
        }
        for (_, pid) in holders {
            if !merged.contains(pid) {
                merged.push(*pid);
            }
        }
        let record = json!({"pids": merged});
        let tmp_path = profile_dir.join("rclaw-holder.json.tmp");
        if std::fs::write(&tmp_path, record.to_string()).is_ok()
            && std::fs::rename(&tmp_path, &record_path).is_ok()
        {
            // 完整见证发布成功**且旧记录并非损坏**才撤销「待核验」标记
            // （R33-04/R34-04/R35-02）：端口回退与损坏旧记录后的部分发布只
            // 补 pid——证据不完整的状态持久保留，只有能覆盖未知持有者的完
            // 整复核（evidence_complete 且旧记录有效），或确认本 profile 已
            // 退净（deregister_holders），才清；发布失败标记保留。
            if evidence_complete && !matches!(old_record, HolderRecord::Corrupt) {
                let _ = std::fs::remove_file(profile_dir.join("rclaw-holder.json.pending"));
            }
        }
    }

    /// 该 profile 已知持有者 pid（R34-02）：进程表 ∪ 跨重启见证 ∪ 启动
    /// 捕获的端口属主——归属确认与 pid 直查共用同一份已知集。
    #[cfg(windows)]
    fn known_holder_pids(&self, profile_dir: &std::path::Path) -> Vec<u32> {
        let mut pids: Vec<u32> = Vec::new();
        // 锁损坏也要读到登记（R33-03 的口子不能因毒锁重开）。
        let registry = match HEADLESS_HOLDERS.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(holders) = registry.get(profile_dir) {
            pids.extend(holders.iter().map(|(_, pid)| *pid));
        }
        drop(registry);
        // 见证损坏（R34-01）：内存表已收集的 pid 仍要判——不得在核对内存
        // 登记之前返回；内存也没有 → 空集（交端口重捕与脚本自愈）。
        match read_holder_record(profile_dir) {
            HolderRecord::Pids(recorded) => pids.extend(recorded),
            HolderRecord::Corrupt | HolderRecord::Missing => {}
        }
        // listener_pids 是**临时监听线索**（R36-01）：未核验的 pid 不能当持
        // 有证据（无关进程重绑端口会把临时窗口挡死）——归属确认只在
        // verify_pid_holds_profile 的正向结果上做。
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    /// 该 profile 已登记持有者的存活判定（R33-03/R34-01）：pid 直查不依赖
    /// CommandLine——命令行变不可读的持有者也拦得住。`Some(true)` = 任一
    /// 已知 pid 仍存活；`Some(false)` = 已知 pid 全部退出；`None` = 没有任何
    /// 可直查的登记（交给端口重捕与脚本核验定夺）。
    #[cfg(windows)]
    fn holders_alive_for(&self, profile_dir: &std::path::Path) -> Option<bool> {
        let pids = self.known_holder_pids(profile_dir);
        if pids.is_empty() {
            return None;
        }
        Some(pids.iter().any(|pid| pid_alive(*pid)))
    }

    /// 确认退净后的登记收尾（R33-06/R34-02）：撤销进程内持有者登记、跨重启
    /// 见证与**启动捕获的端口 pid**——退出钩子不再复查已关净的 profile，旧
    /// 端点记录不残留；清扫按「无见证」+ 只读扫描收尾。见证文件删除失败无
    /// 碍：全部 pid 已死，清扫的存活门会放行。
    #[cfg(windows)]
    fn deregister_holders(&self, profile_dir: &std::path::Path) {
        if let Ok(mut registry) = HEADLESS_HOLDERS.lock() {
            registry.remove(profile_dir);
        }
        if let Ok(mut guard) = self.listener_pids.lock() {
            guard.clear();
        }
        // 旧端点记录一并清除（R35-05）：确认退净后端口可能被无关进程重绑，
        // 重试路径不得再按它查询。
        if let Ok(mut guard) = self.devtools_port.lock() {
            *guard = None;
        }
        let _ = std::fs::remove_file(profile_dir.join("rclaw-holder.json"));
        let _ = std::fs::remove_file(profile_dir.join("rclaw-holder.json.pending"));
    }

    /// 本次启动记录的 DevTools 调试端口（R33-03）。
    #[cfg(windows)]
    fn devtools_port(&self) -> Option<u16> {
        self.devtools_port.lock().ok().and_then(|guard| *guard)
    }

    /// 登记一条未排除监听线索（R39-04）：去重；**未知**（不在已知持有者
    /// 集）监听者出现时，恢复共享 profile 的「待核验」持久标记——宿主退
    /// 出后历史清扫按证据不足保留目录（完整复核证实覆盖前保留）。
    #[cfg(windows)]
    fn register_listener_clue(&self, pid: u32) {
        if let Ok(mut guard) = self.listener_pids.lock() {
            if !guard.contains(&pid) {
                guard.push(pid);
            }
        }
        // 每次观察到未知 pid 都尝试恢复持久待核验标记（R40-03）：写入失败
        // 不再因线索去重而永远跳过（已存在时写入是幂等空转）。
        if !self.permanent && !holder_pending_record(&self.profile_dir) {
            let known = self.known_holder_pids(&self.profile_dir);
            if !known.contains(&pid) {
                let _ = std::fs::write(
                    self.profile_dir.join("rclaw-holder.json.pending"),
                    "pending\n",
                );
            }
        }
    }

    /// 移除一条监听线索（R39-04）：确认持有（转入持有者表）或明确无关时调用。
    #[cfg(windows)]
    fn remove_listener_clue(&self, pid: u32) {
        if let Ok(mut guard) = self.listener_pids.lock() {
            guard.retain(|clue| *clue != pid);
        }
    }

    /// 未解决监听线索的关闭时核验（R37-03）：返回 true = 发现确认持有的
    /// 线索（调用方直接按 Alive 处理）。确认无关/已退出的线索就地清除；
    /// 无法排除的保留并计入 Unknown。
    #[cfg(windows)]
    fn resolve_listener_clues(&self, profile_dir: &std::path::Path) -> bool {
        let clues: Vec<u32> = match self.listener_pids.lock() {
            Ok(guard) => guard.iter().copied().collect(),
            Err(poisoned) => poisoned.into_inner().iter().copied().collect(),
        };
        let mut confirmed_any = false;
        for pid in clues {
            if !pid_alive(pid) {
                // 线索进程已退出：清线索。
                if let Ok(mut guard) = self.listener_pids.lock() {
                    guard.retain(|clue| *clue != pid);
                }
                continue;
            }
            match verify_pid_holds_profile(pid, profile_dir) {
                Ok(Some(holder)) => {
                    self.record_holders(profile_dir, &[holder], false);
                    if let Ok(mut guard) = self.listener_pids.lock() {
                        guard.retain(|clue| *clue != pid);
                    }
                    confirmed_any = true;
                }
                Ok(None) => {
                    if let Ok(mut guard) = self.listener_pids.lock() {
                        guard.retain(|clue| *clue != pid);
                    }
                }
                // 无法排除：保留线索（调用方 Unknown）。
                Err(_) => {}
            }
        }
        // 有无法排除的线索 = 未确认。
        let unresolved = match self.listener_pids.lock() {
            Ok(guard) => !guard.is_empty(),
            Err(poisoned) => !poisoned.into_inner().is_empty(),
        };
        if confirmed_any {
            return true;
        }
        if unresolved {
            // 报告给调用方：有无法排除的线索（把 Unknown 判定交给
            // liveness_verified 主流程——这里用注册表哨兵不可行，直接
            // 由调用方检查 unresolved）。
        }
        false
    }

    /// 判活后处理（R31-03/R31-04/R33-03/R34-01/R34-02/R34-03）：判定顺序——
    /// ① 已知 pid 直查（OpenProcess+SYNCHRONIZE+WaitForSingleObject，不依
    ///   赖 CommandLine）：任一存活 = Alive；返回前做一次**有界身份补全**
    ///   （R34-03：CIM 现在读得到就把映像补进登记，关闭的查杀集合随之更
    ///   新；补不上保留 pid 证据，仍按 Alive）；
    /// ② 端口属主重捕（R34-02）：只认回环监听；命中须与已知 pid 比对确认
    ///   归属——确认 → Alive；有监听但无法确认归属 → 记下待定（可能是未
    ///   登记的本浏览器，也可能是重绑同端口的无关进程），继续脚本复核但
    ///   **不许据此判死**；无监听 = 持有进程已退出的强证据 → 继续；查询
    ///   失败 → 待确认；
    /// ③ 脚本判活 + ④ 全量持有者查询复核（R32-03/R32-04）：命中即登记
    ///   （关闭重试的查杀集合随之更新）；确认无持有者且脚本也 Dead 且②无
    ///   未归属监听 → Dead 并撤销登记（R33-06）；其余一律 Unknown，绝不按
    ///   Dead 放槽。
    #[cfg(windows)]
    fn liveness_verified(&self, profile_dir: &std::path::Path) -> ProfileLiveness {
        // 未解决的历史监听线索（R37-03）：关闭时即使端口重捕为空也要逐个
        // 核验——确认持有 → 登记并 Alive；确认无关/已退出 → 清线索；无法
        // 排除 → Unknown（保留 pending，绝不判 Dead）。这些 pid 同时作为
        // 盲区检测的输入传给全量核验（它们不可读 = 枚举不完整）。
        if self.resolve_listener_clues(profile_dir) {
            return ProfileLiveness::Alive;
        }
        // 仍有无法排除的线索（R37-03）：无法证明退净。
        {
            let unresolved = match self.listener_pids.lock() {
                Ok(guard) => !guard.is_empty(),
                Err(poisoned) => !poisoned.into_inner().is_empty(),
            };
            if unresolved {
                return ProfileLiveness::Unknown;
            }
        }
        if let Some(alive) = self.holders_alive_for(profile_dir) {
            if alive {
                // 只有 pid 的活持有者：做一次有界身份补全（R34-03）——全量
                // 核验 = 完整证据（R35-02）；有盲区只补见证不撤 pending。
                let known = self.known_holder_pids(profile_dir);
                if let Ok((holders, covered)) = verify_profile_holder(profile_dir, &known) {
                    if !holders.is_empty() {
                        self.record_holders(profile_dir, &holders, covered);
                    }
                }
                return ProfileLiveness::Alive;
            }
        }
        if let Some(port) = self.devtools_port() {
            match capture_port_owner(port) {
                Ok(Some(listeners)) => {
                    let mut confirmed_any = false;
                    let mut unclassified_any = false;
                    for (pid, _) in listeners {
                        let known = self.known_holder_pids(profile_dir);
                        if known.contains(&pid) {
                            // 已核验持有者仍在监听：确认归属（部分证据，
                            // R35-02）。
                            let holders = vec![("__unverified__".to_string(), pid)];
                            self.record_holders(profile_dir, &holders, false);
                            confirmed_any = true;
                            continue;
                        }
                        // 未核验监听者（R38-05）：**先登记成线索**（未排除
                        // 即登记），再单 pid 归属核验——确认持有才转入持有
                        // 者表（并清线索）；确认不持有（他人的重绑）清掉线
                        // 索并忽略；无法排除保留线索（下一轮关闭核验再确认，
                        // 不再重复同一证据断点）。本函数是同步路径（连接
                        // /关闭已在阻塞语境调用），核验自身的截止由执行器
                        // 保证。
                        self.register_listener_clue(pid);
                        match verify_pid_holds_profile(pid, &self.profile_dir) {
                            Ok(Some(holder)) => {
                                self.record_holders(profile_dir, &[holder], false);
                                if let Ok(mut guard) = self.listener_pids.lock() {
                                    guard.retain(|clue| *clue != pid);
                                }
                                confirmed_any = true;
                            }
                            Ok(None) => {
                                // 明确不持有：丢弃线索（R36-01）。
                                if let Ok(mut guard) = self.listener_pids.lock() {
                                    guard.retain(|clue| *clue != pid);
                                }
                            }
                            Err(_) => unclassified_any = true,
                        }
                    }
                    if confirmed_any {
                        return ProfileLiveness::Alive;
                    }
                    if unclassified_any {
                        // 有无法归属/排除的监听者：待确认（R35-01）。
                        return ProfileLiveness::Unknown;
                    }
                    // 全部是他人监听：我们的浏览器已退出，继续脚本复核。
                }
                // 无监听：持有进程已退出，继续脚本复核；查询失败：待确认。
                Ok(None) => {}
                Err(_) => return ProfileLiveness::Unknown,
            }
        }
        // 脚本判活（候选范围内 + 任意映像的 argv 命中）。
        let liveness = headless_profile_liveness(profile_dir, &self.exe_identities());
        // 盲区输入（R37-03）：已核验 pid ∪ 未解决线索 pid。
        let known = {
            let mut pids = self.known_holder_pids(profile_dir);
            if let Ok(guard) = self.listener_pids.lock() {
                pids.extend(guard.iter().copied());
            }
            pids.sort_unstable();
            pids.dedup();
            pids
        };
        match verify_profile_holder(profile_dir, &known) {
            Ok((holders, covered)) if !holders.is_empty() => {
                self.record_holders(profile_dir, &holders, covered);
                ProfileLiveness::Alive
            }
            Ok((_, covered)) if liveness == ProfileLiveness::Dead => {
                if !covered {
                    // 有盲区（R36-02）：无法排除不可见持有者，不判死。
                    ProfileLiveness::Unknown
                } else {
                    // 确认退净：登记、见证与端口记录一并撤销（R33-06/R34-02）。
                    self.deregister_holders(profile_dir);
                    ProfileLiveness::Dead
                }
            }
            Ok(_) => ProfileLiveness::Unknown,
            Err(_) => ProfileLiveness::Unknown,
        }
    }

    /// 启动失败原因是否「根本没创建进程」（R30-07/R31-08）：浏览器缺失、
    /// profile 目录创建失败、spawn 失败三类——此时无任何持有者可能存在，
    /// 直接把原始诊断传回调用方，不走清杀/重置/重试。
    fn launch_created_nothing(error: &str) -> bool {
        error.contains("未找到 Chrome/Edge")
            || error.contains("创建浏览器 profile 目录失败")
            || error.contains("拉起无头浏览器失败")
    }

    /// 切换可见模式（true = 用户共享的真实浏览器窗口）。已在跑的实例不受影响：
    /// 调用方随后 close + 重连即以新形态拉起（profile 延续，cookie 信誉保留）。
    pub fn set_visible(&self, visible: bool) {
        self.visible
            .store(visible, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn is_visible(&self) -> bool {
        self.visible.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Windows Edge 的 renderer AppContainer 兼容开关（背景见 `launch_blocking`
    /// 内注释）。仅当实际选中的可执行文件是 `msedge.exe`（含 `RCLAW_BROWSER_EXE`
    /// 指向的 Edge 路径）时传入；Chrome/Chromium 与未知可执行文件未实测，保持
    /// 各自默认策略。非 Windows 平台一律不传。
    fn edge_appcontainer_compat_args(exe: &std::path::Path) -> Vec<std::ffi::OsString> {
        #[cfg(windows)]
        {
            let is_edge = exe
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.eq_ignore_ascii_case("msedge.exe"))
                .unwrap_or(false);
            if is_edge {
                return vec![std::ffi::OsString::from(
                    "--disable-features=RendererAppContainer",
                )];
            }
            Vec::new()
        }
        #[cfg(not(windows))]
        {
            let _ = exe;
            Vec::new()
        }
    }

    /// 候选可执行文件：环境覆盖 → Windows 常规安装位 → Linux/macOS 常规位。
    fn candidate_exes() -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        if let Ok(override_exe) = std::env::var("RCLAW_BROWSER_EXE") {
            if !override_exe.trim().is_empty() {
                out.push(std::path::PathBuf::from(override_exe));
            }
        }
        let mut push = |path: Option<std::path::PathBuf>| {
            if let Some(path) = path {
                out.push(path);
            }
        };
        #[cfg(windows)]
        {
            let roots = [
                std::env::var("PROGRAMFILES").ok(),
                std::env::var("ProgramFiles(x86)").ok(),
                std::env::var("LOCALAPPDATA").ok(),
            ];
            for root in roots.into_iter().flatten() {
                let root = std::path::PathBuf::from(root);
                push(Some(root.join("Google/Chrome/Application/chrome.exe")));
                push(Some(root.join("Chromium/Application/chrome.exe")));
                push(Some(root.join("Microsoft/Edge/Application/msedge.exe")));
            }
        }
        #[cfg(not(windows))]
        {
            for path in [
                "/usr/bin/google-chrome-stable",
                "/usr/bin/google-chrome",
                "/usr/bin/chromium",
                "/usr/bin/chromium-browser",
                "/snap/bin/chromium",
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                "/Applications/Chromium.app/Contents/MacOS/Chromium",
                "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            ] {
                push(Some(std::path::PathBuf::from(path)));
            }
        }
        out
    }

    /// 拉起无头实例：stderr 上等 `DevTools listening on ws://127.0.0.1:<port>/…`
    /// 行拿调试端口（--remote-debugging-port=0 由内核自选）。
    async fn launch(&self) -> Result<RunningChromium, String> {
        // 首次拉起前顺手清一次历史崩溃孤儿（后台线程，不阻塞启动）。
        SWEEP_ONCE.call_once(|| {
            std::thread::spawn(sweep_stale_orphans);
        });
        #[allow(clippy::type_complexity)]
        #[allow(clippy::too_many_arguments)]
        fn launch_blocking(
            exe: std::path::PathBuf,
            profile: std::path::PathBuf,
            startup_args: &[&str],
            closed: std::sync::Arc<std::sync::atomic::AtomicBool>,
            cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
            registration: LaunchRegistration,
            exes: Vec<String>,
            bind_login_page: bool,
            deadline: std::time::Instant,
        ) -> Result<(u16, Option<(u32, i64)>, Option<String>), String> {
            use std::io::BufRead as _;
            // 登记由**任务自己**持有到最后（R24-02/R25-03）：外层超时、调用方
            // future 被丢弃、闭包未开始就丢弃，都会撤销这一份登记。
            let _registration = registration;
            let aborted = || {
                closed.load(std::sync::atomic::Ordering::SeqCst)
                    || cancel.load(std::sync::atomic::Ordering::SeqCst)
            };
            if aborted() {
                return Err("浏览器启动已取消".to_string());
            }
            // 上次崩溃实例可能遗留旧端口文件：启动前先清（spawn 之后再清会
            // 竞态删除本次的就绪信号——Edge 写文件早于我们的删除）。NotFound
            // 属正常；删除失败也只是退回 stderr 行信号，不阻断。
            let port_file = profile.join("DevToolsActivePort");
            match std::fs::remove_file(&port_file) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) if bind_login_page => {
                    return Err(format!("无法清理旧浏览器调试端口记录: {error}"));
                }
                Err(error) => tracing::debug!("清理旧 DevToolsActivePort 失败: {error}"),
            }
            // 从 scrub 到 spawn 持有 env 读锁，与宿主注入凭据的写锁互斥。
            let spawn_guard = crate::env_guard::spawn_read_guard();
            // 等锁期间可能已被关闭/取消：绝不在取消之后创建浏览器。
            if aborted() {
                drop(spawn_guard);
                return Err("浏览器启动已取消".to_string());
            }
            let mut command = std::process::Command::new(&exe);
            // 宿主注入的敏感环境变量（如 gbrain 凭据）不传给浏览器进程。
            crate::env_guard::scrub_std_command(&mut command);
            command
                .arg("--remote-debugging-port=0")
                // Chromium 开关值必须同参数（= 连接）：拆成两个参数时路径会被当
                // 成位置参数（URL），profile 落回默认目录——撞上已运行的实例
                // 就立即退出，stderr 随之关闭。
                // OsString 拼接（R38-06）：非 UTF-8 的 profile 目录不再经
                // display() 变形——浏览器实际收到的目录与宿主登记、查杀
                // /复核比较的字节一致。
                .arg({
                    let mut flag = std::ffi::OsString::from("--user-data-dir=");
                    flag.push(profile.as_os_str());
                    flag
                })
                .args(["--no-first-run", "--no-default-browser-check"])
                // Windows Edge 兼容开关（R47 评审 P1-1：平台 + 可执行文件门控，
                // 见 Self::edge_appcontainer_compat_args）。实测环境 Win11
                // 26300 / Edge 158.0.4370.45：父进程为 rustc 编译产物时，Edge
                // 的 renderer AppContainer（LowBox）创建渲染进程失败——CDP
                // SystemInfo renderers=0、页面级 Page.enable 超时，登录窗口与
                // gbrain headless 全不可用；bash/PowerShell 直接拉起同参正常
                // （二分证据见交接文档 §18）。关闭该特性后登录参数与 headless
                // 均实测恢复；渲染进程仍保留 Windows 基础 renderer 沙箱
                // （受限 token + job + 完整性限制），只去掉 AppContainer 这层
                // LowBox 资源边界。OS 级精确触发条件未定位。`--disable-features`
                // 同名参数按最后一个值解析（R47 评审 P2-1）：未来新增要禁用的
                // 特性时，必须在此合并为同一个逗号分隔参数，不得再开第二个传参点。
                .args(HeadlessChromiumTransport::edge_appcontainer_compat_args(
                    &exe,
                ))
                .args(startup_args);
            command
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped());
            let spawn_result = command.spawn();
            // spawn 已返回：立即放锁，20s 端口就绪等待不持有 env 读锁。
            drop(spawn_guard);
            let mut child = spawn_result.map_err(|e| format!("拉起无头浏览器失败: {e}"))?;
            // 启动期间被取消（R24-02）：已经创建的 child 由本任务关停并确认退出。
            if aborted() {
                kill_launched_child(child, &profile, &exes);
                return Err("浏览器启动已取消".to_string());
            }
            let Some(stderr) = child.stderr.take() else {
                kill_launched_child(child, &profile, &exes);
                return Err("无头浏览器 stderr 不可读".to_string());
            };
            // stderr 必须持续排空——管道写满（64KB）会反过来阻塞浏览器进程本身
            // （Playwright 同款后台泵）。DevTools 端口的就绪信号有 两 路（先到
            // 先得）：stderr 的 "DevTools listening on ws://…" 行（老内核），
            // 以及 profile 目录下 DevToolsActivePort 文件首行（Chromium 标准
            // 行为；实测 Edge 155 起 stderr 行不再输出，只剩文件信号）。
            let (tx, rx) = std::sync::mpsc::channel::<(Option<u16>, Vec<String>)>();
            let mut sent = false;
            std::thread::spawn(move || {
                let mut seen: Vec<String> = Vec::new();
                let mut port: Option<u16> = None;
                for line in std::io::BufReader::new(stderr).lines() {
                    let line = match line {
                        Ok(line) => line,
                        Err(_) => break,
                    };
                    if port.is_some() {
                        continue;
                    }
                    if let Some(rest) = line.strip_prefix("DevTools listening on ws://") {
                        let authority = rest.split('/').next().unwrap_or_default();
                        if let Some(found) = authority
                            .rsplit(':')
                            .next()
                            .and_then(|p| p.parse::<u16>().ok())
                        {
                            port = Some(found);
                            sent = true;
                            let _ = tx.send((port, std::mem::take(&mut seen)));
                            continue;
                        }
                    }
                    if seen.len() < 3 && !line.trim().is_empty() {
                        seen.push(line);
                    }
                }
                // EOF = 进程已退出（或从未报端口）：把结局带回主路径（端口已
                // 发过则不重发——主路径可能已消费）。
                if !sent {
                    let _ = tx.send((port, seen));
                }
            });
            loop {
                let ready = || {
                    let content = std::fs::read_to_string(&port_file).ok()?;
                    let mut lines = content.lines();
                    let port = lines.next()?.trim().parse::<u16>().ok()?;
                    if !bind_login_page {
                        return Some((port, None));
                    }
                    let path = lines.next()?.trim();
                    let browser_id = path.strip_prefix("/devtools/browser/")?;
                    devtools_path_segment(browser_id).then(|| (port, Some(path.to_string())))
                };
                let endpoint = if bind_login_page {
                    ready()
                } else {
                    rx.try_recv()
                        .ok()
                        .and_then(|(port, _)| port.map(|port| (port, None)))
                        .or_else(ready)
                };
                if let Some((port, browser_path)) = endpoint {
                    // 在启动任务中固定刚就绪的监听进程，首次拨号还要核对它的 profile。
                    let mut owner = None;
                    if bind_login_page {
                        for attempt in 0..3 {
                            if attempt != 0 {
                                let remaining =
                                    deadline.saturating_duration_since(std::time::Instant::now());
                                std::thread::sleep(remaining.min(Duration::from_millis(50)));
                            }
                            if aborted() || std::time::Instant::now() >= deadline {
                                break;
                            }
                            owner = login_listener_at_start(port);
                            if owner.is_some() {
                                break;
                            }
                        }
                    }
                    if std::time::Instant::now() >= deadline {
                        kill_launched_child(child, &profile, &exes);
                        return Err("等待无头浏览器调试端口超时".to_string());
                    }
                    register_started_child(&profile, &closed, &cancel, child, port, &exes)?;
                    return Ok((port, owner, browser_path));
                }
                match child.try_wait() {
                    // 非零退出 = 真失败（策略拦截 / profile 锁 / 参数不识别），
                    // 快速报错带回 stderr 前几行。
                    Ok(Some(status)) if !status.success() => {
                        let mut seen = Vec::new();
                        while let Ok((_, lines)) = rx.try_recv() {
                            if seen.is_empty() {
                                seen = lines;
                            }
                        }
                        return Err(format!(
                            "无头浏览器未报调试端口即退出（前几行: {seen:?}，退出状态: {status}）"
                        ));
                    }
                    // 退出码 0 = Edge 155+ 启动器交接：真浏览器是分离进程，
                    // 端口文件随后出现——继续等文件到 deadline，不判失败。
                    Ok(Some(_)) => {}
                    Ok(None) => {}
                    Err(error) => {
                        return Err(format!("探测无头浏览器状态失败: {error}"));
                    }
                }
                if aborted() {
                    kill_launched_child(child, &profile, &exes);
                    return Err("浏览器启动已取消".to_string());
                }
                if std::time::Instant::now() >= deadline {
                    kill_launched_child(child, &profile, &exes);
                    return Err(
                        "等待无头浏览器调试端口超时（20s 内未读到 DevToolsActivePort / stderr 端口行）"
                            .to_string(),
                    );
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }

        let exe = Self::candidate_exes()
            .into_iter()
            .find(|path| path.is_file())
            .ok_or_else(|| {
                "未找到 Chrome/Edge：请安装（或用 RCLAW_BROWSER_EXE 指定可执行文件路径）"
                    .to_string()
            })?;
        // 登记实际选中的可执行身份（R27-04/R28-07）：查杀/判活用「登记身份 +
        // 完整候选清单」——启动器交接后的真浏览器映像也能命中。
        #[cfg(windows)]
        {
            if let Ok(mut guard) = self.chosen_exe.lock() {
                *guard = Some(normalized_exe_identity(&exe));
            }
        }
        let exes: Vec<String> = self.exe_identities();
        let profile = self.profile_dir.clone();
        tokio::fs::create_dir_all(&profile)
            .await
            .map_err(|e| format!("创建浏览器 profile 目录失败: {e}"))?;
        // 共享浏览器启动前先持久化「待核验」状态（R33-04/R34-04）：此后任何
        // 时刻宿主退出，历史清扫都按证据不足保留目录，直到完整持有者见证
        // 发布。写入失败 = 无法留下待核验状态 → 不启动（没有这份状态，宿主
        // 退出后清扫可能把表外持有者连同 profile 一起删掉）。
        #[cfg(windows)]
        if !self.permanent {
            std::fs::write(
                self.profile_dir.join("rclaw-holder.json.pending"),
                "pending\n",
            )
            .map_err(|e| format!("写入浏览器待核验标记失败: {e}"))?;
        }
        let startup_args: &[&str] = if self.bind_login_page {
            // 登录实例只显示 Target.createTarget 创建的窗口。
            &["--start-maximized", "--no-startup-window"]
        } else if self.is_visible() {
            &["--start-maximized", "about:blank"]
        } else {
            &[
                "--headless=new",
                "--disable-gpu",
                "--hide-scrollbars",
                "about:blank",
            ]
        };
        // 原子领取本次启动登记（R25-03）：已有在途任务时等待它结束；绝不
        // 覆盖仍在清理的旧登记（否则旧任务对新连接/关闭不可见）。
        let registration = {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(registration) = launching_begin(&profile) {
                    break registration;
                }
                if std::time::Instant::now() >= deadline {
                    return Err("浏览器启动仍在收尾，请稍后重试".to_string());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        // 本次启动的取消位（R24-02）：任务持有到真正结束；关闭流程/外层超时
        // 都只置位，由任务负责关停已经创建的 child 并撤销登记。
        let cancel = registration.flag.clone();
        /// 调用 future 在 await 处被丢弃时通知任务取消（否则它会在无人接收
        /// 结果的情况下把浏览器拉起来）。
        struct LaunchCallGuard {
            cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
            armed: bool,
        }
        impl Drop for LaunchCallGuard {
            fn drop(&mut self) {
                if self.armed {
                    self.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
        }
        let mut call_guard = LaunchCallGuard {
            cancel: cancel.clone(),
            armed: true,
        };
        let closed = self.closed.clone();
        let bind_login_page = self.bind_login_page;
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let job = tokio::task::spawn_blocking(move || {
            launch_blocking(
                exe,
                profile,
                startup_args,
                closed,
                cancel,
                registration,
                exes,
                bind_login_page,
                deadline,
            )
        });
        // stderr 行读取是阻塞循环：外层限时兜底（内核异常时不无限等）。超时
        // 只返回调用错误；任务由取消位收尾，登记一直保留到它真正结束。
        let spawned = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), job).await;
        let (port, login_owner, login_browser_path) = match spawned {
            Ok(Ok(Ok(result))) => result,
            Ok(Ok(Err(error))) => {
                call_guard.armed = false;
                return Err(error);
            }
            Ok(Err(join_error)) => {
                call_guard.armed = false;
                return Err(format!("调度无头浏览器启动失败: {join_error}"));
            }
            Err(_) => {
                call_guard
                    .cancel
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                call_guard.armed = false;
                return Err("等待无头浏览器调试端口超时".to_string());
            }
        };
        call_guard.armed = false;
        // 端口就绪后核验**实际持有者**（R30-06/R31-03/R31-04）：启动器交接后
        // 的分离进程可能是候选表外的自定义 Chromium；按 profile 实参核对身份
        // 并登记（含 pid）。空结果/失败不再永久闩锁——关闭时的全量复核自愈
        // （liveness_verified 对 Dead 的补核验）。
        #[cfg(windows)]
        {
            // 记下 DevTools 端口（R33-03）：关闭路径重捕监听进程 pid 用。
            if let Ok(mut guard) = self.devtools_port.lock() {
                *guard = Some(port);
            }
            let profile_for_holder = self.profile_dir.clone();
            let known_for_holder = self.known_holder_pids(&self.profile_dir);
            let verify = tokio::task::spawn_blocking(move || {
                verify_profile_holder(&profile_for_holder, &known_for_holder)
            });
            match tokio::time::timeout(Duration::from_secs(10), verify).await {
                // 全量核验命中（R30-06/R36-02）：covered 才算完整证据。
                Ok(Ok(Ok((holders, covered)))) if !holders.is_empty() => {
                    self.record_holders(&self.profile_dir, &holders, covered);
                }
                // 核验失败或确认空（R33-03/R34-02/R35-01）：捕获 127.0.0.1
                // 上本端口的监听者。**未核验 pid 只是临时监听线索**（写
                // listener_pids，不进持有者登记）——逐个做 profile 实参核
                // 验：确认持有才登记（并清线索）；确认不持有丢弃线索；无
                // 法排除保留线索（关闭重查再确认）。**全部属主都被明确否
                // 认**（R36-03）= 我们的浏览器不在这个端口上（已退出且被
                // 其它进程重绑）→ 返回可重试错误，不交付该端点。
                _ => {
                    let capture = tokio::task::spawn_blocking(move || capture_port_owner(port));
                    let listeners =
                        match tokio::time::timeout(Duration::from_secs(8), capture).await {
                            Ok(Ok(Ok(Some(listeners)))) => listeners,
                            _ => Vec::new(),
                        };
                    let mut denied = 0usize;
                    let mut unresolved = 0usize;
                    // 整批先登记（R40-03）：逐 pid 核验的 await 间隙里，未
                    // 轮到的 pid 也已在关闭路径的线索表中（丢弃连接 future
                    // 不再漏线索）。
                    for (pid, _) in listeners.iter() {
                        self.register_listener_clue(*pid);
                    }
                    for (pid, _) in listeners.iter() {
                        let pid = *pid;
                        let profile_for_pid = self.profile_dir.clone();
                        let verify = tokio::task::spawn_blocking(move || {
                            verify_pid_holds_profile(pid, &profile_for_pid)
                        });
                        match tokio::time::timeout(Duration::from_secs(8), verify).await {
                            Ok(Ok(Ok(Some(holder)))) => {
                                self.record_holders(&self.profile_dir, &[holder], false);
                                if let Ok(mut guard) = self.listener_pids.lock() {
                                    guard.retain(|known| *known != pid);
                                }
                            }
                            Ok(Ok(Ok(None))) => {
                                denied += 1;
                                if let Ok(mut guard) = self.listener_pids.lock() {
                                    guard.retain(|known| *known != pid);
                                }
                            }
                            // 无法排除：保留线索，关闭重查再确认。
                            _ => unresolved += 1,
                        }
                    }
                    if !listeners.is_empty() && unresolved == 0 && denied == listeners.len() {
                        return Err(
                            "浏览器调试端口已被其它进程占用（原浏览器已退出），请重试".to_string()
                        );
                    }
                }
            }
        }

        Ok(RunningChromium {
            endpoint: format!("http://127.0.0.1:{port}"),
            login_owner,
            login_browser_path,
            login_page: None,
        })
    }

    /// endpoint（http://127.0.0.1:<port>）→ 调试端口（R37-02）。
    fn endpoint_port(endpoint: &str) -> Option<u16> {
        endpoint.rsplit(':').next()?.parse().ok()
    }

    async fn connect_login_page(
        &self,
        run: &mut RunningChromium,
    ) -> Result<(RawStream, String), String> {
        let port = Self::endpoint_port(&run.endpoint)
            .ok_or_else(|| "登录浏览器缺少调试端口".to_string())?;
        let expected_owner = run
            .login_owner
            .ok_or_else(|| "浏览器启动时无法确认调试端口归属".to_string())?;
        let unavailable = || LOGIN_PAGE_UNAVAILABLE.to_string();
        #[cfg(windows)]
        if match ProcessAnchor::find(expected_owner.0) {
            Ok(None) => true,
            Ok(Some(anchor)) => anchor.creation != expected_owner.1 || anchor.exited(),
            Err(_) => false,
        } {
            return Err(unavailable());
        }
        let gate = ensure_port_ownership(self, port)
            .await?
            .ok_or_else(unavailable)?;
        if gate.fresh.as_slice() != [expected_owner] {
            return Err(unavailable());
        }
        let dial = || async {
            let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .map_err(|error| format!("连接登录浏览器失败: {error}"))?;
            let owner = check_connection_owner(Some(&gate), port, &stream, Some(self))
                .await
                .map_err(|error| match error {
                    TryConnectError::Pending(msg) | TryConnectError::Other(msg) => msg,
                    TryConnectError::Definite(_) => unavailable(),
                })?
                .ok_or_else(|| "登录浏览器缺少可核验的连接归属".to_string())?;
            if owner != expected_owner {
                return Err(unavailable());
            }
            Ok(stream)
        };
        if run.login_page.is_none() {
            let request = format!(
                "GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            );
            let mut version_stream = dial().await?;
            let path = browser_ws_path(
                &devtools_http_body(&mut version_stream, request.as_bytes()).await?,
                port,
            )?;
            if run.login_browser_path.as_deref() != Some(path.as_str()) {
                return Err(unavailable());
            }
            drop(version_stream);
            let browser_stream = dial().await?;
            let ws = ws_over_path(Box::new(browser_stream), &path).await?;
            let (tx, rx) = mpsc::channel(1);
            let (load_tx, load_rx) = watch::channel(0);
            tokio::spawn(run_connection(ws, rx, load_tx));
            let browser = Session { tx, load_rx };
            if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("登录浏览器已关闭".to_string());
            }
            run.login_page = Some(Err("登录页创建结果未确认，请重新打开登录窗口".to_string()));
            let response = browser
                .call(
                    "Target.createTarget",
                    json!({ "url": "about:blank", "newWindow": true }),
                    Duration::from_secs(10),
                )
                .await?;
            let target = response
                .get("targetId")
                .and_then(Value::as_str)
                .filter(|id| devtools_path_segment(id))
                .ok_or_else(|| "登录页返回了无效的 targetId".to_string())?;
            run.login_page = Some(Ok(target.to_string()));
        } else if let Some(Ok(id)) = run.login_page.as_ref() {
            // 重连时只确认原页仍存在；明确找不到时结束登录。
            let mut probe = dial().await?;
            let body = devtools_http_body(&mut probe, HTTP_JSON_LIST).await?;
            let targets: Vec<Value> = serde_json::from_str(&body)
                .map_err(|_| "无法读取登录浏览器的页面列表".to_string())?;
            if !targets.iter().any(|target| {
                target.get("id").and_then(Value::as_str) == Some(id.as_str())
                    && target.get("type").and_then(Value::as_str) == Some("page")
            }) {
                return Err(unavailable());
            }
        }

        let page = match &run.login_page {
            Some(Ok(page)) => page,
            Some(Err(error)) => return Err(error.clone()),
            None => return Err("登录页尚未绑定".to_string()),
        };
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(unavailable());
        }
        let stream = dial().await?;
        Ok((Box::new(stream), page.clone()))
    }

    /// 对 endpoint 做探测 + page WS 原始流（两次连接：探测一发一收，WS 独占）。
    /// `gate`（R38-03）：Windows 上每次拨号后、使用连接前核对**实际连接**
    /// 的对端属主（探测与页面连接各自核对——两次拨号之间监听者可能换主）；
    /// `publisher`（R39-04）负责把门里发现的未知 pid 登记成线索。失败分类
    /// 见 [`TryConnectError`]（R39-03：未决不重建缓存实例）。
    async fn try_connect_page(
        endpoint: &str,
        gate: Option<&PortGate>,
        publisher: Option<&HeadlessChromiumTransport>,
    ) -> Result<(RawStream, String), TryConnectError> {
        let authority = endpoint
            .split("//")
            .nth(1)
            .ok_or_else(|| TryConnectError::Other(format!("调试端点非法: {endpoint}")))?;
        let mut parts = authority.split(':');
        let host = parts.next().unwrap_or("127.0.0.1").to_string();
        let port: u16 = parts
            .next()
            .and_then(|p| p.parse().ok())
            .ok_or_else(|| TryConnectError::Other(format!("调试端点缺少端口: {endpoint}")))?;
        {
            let mut stream = tokio::net::TcpStream::connect((host.as_str(), port))
                .await
                .map_err(|e| TryConnectError::Other(format!("连接调试端口失败: {e}")))?;
            // R38-03：发送探测前核对实际连接的属主。
            check_connection_owner(gate, port, &stream, publisher).await?;
            let target = probe_page_target(&mut stream)
                .await
                .map_err(TryConnectError::Other)?;
            drop(stream);
            let ws_stream = tokio::net::TcpStream::connect((host.as_str(), port))
                .await
                .map_err(|e| TryConnectError::Other(format!("连接调试端口失败: {e}")))?;
            // R38-03：交付页面流前再次核对。
            check_connection_owner(gate, port, &ws_stream, publisher).await?;
            Ok((Box::new(ws_stream), target))
        }
    }
}

/// 实际 TCP 连接的对端属主（R38-03，windows）：GetExtendedTcpTable
/// （TCP_TABLE_OWNER_PID_CONNECTIONS）里查**已建立**的
/// `127.0.0.1:<port> ↔ 127.0.0.1:<remote_port>` 行，返回属主 pid。行缺失
/// = 连接已消失（Ok(None)）；查询失败 = Err。
#[cfg(windows)]
fn established_connection_owner(port: u16, remote_port: u16) -> Result<Option<u32>, String> {
    tcp_connection_owner(port, Some(remote_port))
}

#[cfg(windows)]
fn login_listener_at_start(port: u16) -> Option<(u32, i64)> {
    let pid = tcp_connection_owner(port, None).ok()??;
    let anchor = ProcessAnchor::open(pid).ok()?;
    if tcp_connection_owner(port, None).ok()? != Some(pid) || !anchor.still_alive() {
        return None;
    }
    Some((pid, anchor.creation))
}

#[cfg(not(windows))]
fn login_listener_at_start(_port: u16) -> Option<(u32, i64)> {
    None
}

#[cfg(windows)]
fn tcp_connection_owner(port: u16, remote_port: Option<u16>) -> Result<Option<u32>, String> {
    const TCP_TABLE_OWNER_PID_CONNECTIONS: u32 = 4;
    const TCP_TABLE_OWNER_PID_LISTENER: u32 = 3;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const AF_INET: u32 = 2;
    const MIB_TCP_STATE_ESTAB: u32 = 5;
    const MIB_TCP_STATE_LISTEN: u32 = 2;
    // 127.0.0.1 网络序字节复制进小端 DWORD 的值。
    const LOCALHOST_NET: u32 = 0x0100_007F;
    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(
            p_tcp_table: *mut core::ffi::c_void,
            pdw_size: *mut u32,
            b_order: i32,
            ul_af: u32,
            table_class: u32,
            reserved: u32,
        ) -> u32;
    }
    let (table_class, state) = if remote_port.is_some() {
        (TCP_TABLE_OWNER_PID_CONNECTIONS, MIB_TCP_STATE_ESTAB)
    } else {
        (TCP_TABLE_OWNER_PID_LISTENER, MIB_TCP_STATE_LISTEN)
    };
    let query = |buffer: &mut Vec<u8>, size: &mut u32| unsafe {
        GetExtendedTcpTable(
            buffer.as_mut_ptr() as *mut core::ffi::c_void,
            size,
            1,
            AF_INET,
            table_class,
            0,
        )
    };
    let mut size: u32 = 16 * 1024;
    let mut buffer = vec![0u8; size as usize];
    let mut rc = query(&mut buffer, &mut size);
    if rc == ERROR_INSUFFICIENT_BUFFER {
        buffer = vec![0u8; size as usize];
        rc = query(&mut buffer, &mut size);
    }
    if rc != 0 {
        return Err(format!("TCP 连接表查询失败（{rc}）"));
    }
    let total = size as usize;
    if total < 4 {
        return Err("TCP 连接表数据不完整".to_string());
    }
    let entries = u32::from_ne_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
    // MIB_TCPROW_OWNER_PID：state/localAddr/localPort/remoteAddr/remotePort
    // /pid（各 4 字节，紧跟表头）。
    const ROW_SIZE: usize = 24;
    if total < 4 + entries * ROW_SIZE {
        return Err("TCP 连接表数据不完整".to_string());
    }
    for index in 0..entries {
        let base = 4 + index * ROW_SIZE;
        let read = |at: usize| {
            u32::from_ne_bytes([
                buffer[base + at],
                buffer[base + at + 1],
                buffer[base + at + 2],
                buffer[base + at + 3],
            ])
        };
        if read(0) != state {
            continue;
        }
        if read(4) != LOCALHOST_NET {
            continue;
        }
        // 端口在 DWORD 低 16 位、网络序（netstat 同法：ntohs(低 16 位)）。
        let local = u16::from_be((read(8) & 0xffff) as u16);
        if local != port {
            continue;
        }
        if let Some(remote_port) = remote_port {
            let remote = u16::from_be((read(16) & 0xffff) as u16);
            if read(12) != LOCALHOST_NET || remote != remote_port {
                continue;
            }
        }
        let pid = read(20);
        return Ok((pid != 0).then_some(pid));
    }
    Ok(None)
}

/// try_connect_page 的失败分类（R39-03）：`Pending` = 查询未决/无法确认
///（连接门判定为「暂时」）——缓存端点保留，可重试，不重建；`Definite`
/// = 连接门当场核验对端不持有本 profile（明确换主）——按失效重建；
/// `Other` = 普通连接/协议错误——按既有失效路径重建。
#[cfg_attr(not(windows), allow(dead_code))]
enum TryConnectError {
    Pending(String),
    Definite(String),
    Other(String),
}

/// 连接门（R38-03）：核对**实际建立的 TCP 连接**的对端属主。Windows 上
/// 只认「本轮归属核验刚通过 argv 的进程（按 pid + 进程创建时间绑定）」；
/// 历史/见证 pid 集合不含创建时间，不再当连接授权（PID 复用不穿透）。
/// 非 Windows 恒放行（无独立进程归属可核）。
#[cfg_attr(not(windows), allow(dead_code))]
struct PortGate {
    #[cfg_attr(not(windows), allow(dead_code))]
    profile: std::path::PathBuf,
    #[cfg_attr(not(windows), allow(dead_code))]
    fresh: Vec<(u32, i64)>,
}

impl PortGate {
    /// 非 Windows 的直通门（`check_connection_owner` 不做核对）。
    #[cfg(not(windows))]
    fn passthrough() -> Self {
        PortGate {
            profile: std::path::PathBuf::new(),
            fresh: Vec::new(),
        }
    }

    /// 核对实际连接的属主（windows，R38-03/R39-02/R39-03/R39-04）：连接
    /// 表查**已建立**行的属主 pid——本轮核验通过且创建时间未变 → 放行；
    /// 否则按新进程做一次**锚定** argv 核验（此刻的核验才是连接授权）。
    /// 未知 pid 先登记成线索（R39-04，`publisher` 负责登记/转移）；明确
    /// 换主与查询未决分类返回（R39-03：未决不重建缓存实例）。
    #[cfg(windows)]
    fn check(
        &self,
        port: u16,
        stream: &tokio::net::TcpStream,
        publisher: Option<&HeadlessChromiumTransport>,
    ) -> Result<(u32, i64), TryConnectError> {
        let local = stream.local_addr().map_err(|error| {
            TryConnectError::Pending(format!("连接对端归属无法确认（本地地址不可读）: {error}",))
        })?;
        let pid = match established_connection_owner(port, local.port()) {
            Ok(Some(pid)) => pid,
            // 行缺失（R39-03）：连接刚建立就消失 = 无法确认，按未决处理
            //（保留端点，下一次 connect 经 ensure 重新定夺）。
            Ok(None) => {
                return Err(TryConnectError::Pending(
                    "连接对端进程无法确认（连接已消失）".to_string(),
                ));
            }
            Err(error) => return Err(TryConnectError::Pending(error)),
        };
        // 未排除即登记（R39-04）：未知 pid 先登记成线索（确认无关/核验通过
        // 才移除）。
        if let Some(transport) = publisher {
            if !transport.known_holder_pids(&self.profile).contains(&pid) {
                transport.register_listener_clue(pid);
            }
        }
        // 锚定句柄（R40-01）：同句柄完成创建时间比对 / argv 核验 + 存活确认
        // + 连接行复查——表采样与核验之间的实例变化不再穿透。
        let anchor = match ProcessAnchor::open(pid) {
            Ok(anchor) => anchor,
            Err(_) => {
                return Err(TryConnectError::Pending(
                    "连接对端进程身份无法锚定".to_string(),
                ));
            }
        };
        // ① 创建时间比对（fresh 命中 = 本轮归属核验已通过 argv，且证据与创
        // 建时间同实例——创建时间一致即可传递）。
        let fresh_hit = self
            .fresh
            .iter()
            .any(|(known, born)| *known == pid && *born == anchor.creation);
        // argv 核验的命中持有者：**复查通过后才**发布（R41-01）。
        let mut verified_holder: Option<(String, u32)> = None;
        if !fresh_hit {
            // ② 锚定 argv 核验（句柄存活期间运行；回包 PID 必须一致）。
            match anchor.verify_argv(pid, &self.profile) {
                Ok(Some(holder)) => verified_holder = Some(holder),
                // 对端进程当场核验为不持有本 profile（R39-03）：**先复查**
                //（R41-01）——查询期间进程退出/连接行消失/换主时按未决处理，
                // 绝不据此清缓存重建；行与实例都稳定才判明确失效。
                Ok(None) => {
                    // 明确否认：**先复查连接行**（登记异 PID）**再复查同一
                    // 锚**——都稳定才清线索并判失效（R41-01/R42-01：查询
                    // 期间退出/换主/缺行一律按未决处理，绝不据此清缓存）。
                    match established_connection_owner(port, local.port()) {
                        Ok(Some(row_pid)) if row_pid == pid => {}
                        // 复查发现新监听者：先登记成线索再按未决处理（关闭
                        // 路径能读到）。
                        Ok(Some(new_pid)) => {
                            if let Some(transport) = publisher {
                                transport.register_listener_clue(new_pid);
                            }
                            return Err(TryConnectError::Pending(
                                "连接对端进程无法确认（连接行已变化）".to_string(),
                            ));
                        }
                        _ => {
                            return Err(TryConnectError::Pending(
                                "连接对端进程无法确认（连接行已变化）".to_string(),
                            ));
                        }
                    }
                    if !anchor.still_alive() {
                        return Err(TryConnectError::Pending(
                            "连接对端进程已退出（归属证据作废）".to_string(),
                        ));
                    }
                    // 行与实例都稳定：明确否认成立（清线索 + Definite）。
                    if let Some(transport) = publisher {
                        transport.remove_listener_clue(pid);
                    }
                    return Err(TryConnectError::Definite(
                        "连接对端进程不持有本 profile（调试端口已被其它进程接管）".to_string(),
                    ));
                }
                Err(_) => {
                    return Err(TryConnectError::Pending(
                        "连接对端进程无法确认归属，请重试".to_string(),
                    ));
                }
            }
        }
        // ③ 放行/发布前复查（R40-01/R41-01/R42-01）：**先查连接行**（登记
        // 异 PID）**再查同一锚存活**——都稳定才发布/放行。
        match established_connection_owner(port, local.port()) {
            Ok(Some(row_pid)) if row_pid == pid => {}
            Ok(Some(new_pid)) => {
                if let Some(transport) = publisher {
                    transport.register_listener_clue(new_pid);
                }
                return Err(TryConnectError::Pending(
                    "连接对端进程无法确认（连接行已变化）".to_string(),
                ));
            }
            _ => {
                return Err(TryConnectError::Pending(
                    "连接对端进程无法确认（连接行已变化）".to_string(),
                ));
            }
        }
        if !anchor.still_alive() {
            return Err(TryConnectError::Pending(
                "连接对端进程已退出（归属证据作废）".to_string(),
            ));
        }
        // 复查通过：发布 argv 命中的持有者并转移线索。
        if let (Some(transport), Some(holder)) = (publisher, verified_holder.as_ref()) {
            transport.record_holders(&self.profile, std::slice::from_ref(holder), false);
        }
        if let Some(transport) = publisher {
            transport.remove_listener_clue(pid);
        }
        Ok((pid, anchor.creation))
    }
}

/// 连接属主核对（R38-03/R39-04）：探测与页面连接各自核对——两次拨号之间
/// 监听者可能换主；`publisher` 负责线索登记/转移。非 Windows 无独立进程
/// 归属可核，恒放行。
#[cfg(windows)]
async fn check_connection_owner(
    gate: Option<&PortGate>,
    port: u16,
    stream: &tokio::net::TcpStream,
    publisher: Option<&HeadlessChromiumTransport>,
) -> Result<Option<(u32, i64)>, TryConnectError> {
    match gate {
        Some(gate) => gate.check(port, stream, publisher).map(Some),
        None => Ok(None),
    }
}

#[cfg(not(windows))]
async fn check_connection_owner(
    _gate: Option<&PortGate>,
    _port: u16,
    _stream: &tokio::net::TcpStream,
    _publisher: Option<&HeadlessChromiumTransport>,
) -> Result<Option<(u32, i64)>, TryConnectError> {
    Ok(None)
}

/// 当前回环监听 pid 的归属确认（R37-02/R38-01/R39-02/R39-04，windows）：
/// **两段式**——阶段 1 只做端口快照（自有输入），拿到清单**先登记成线
/// 索**（R39-04：核验任务整体超时/被丢弃时，关闭流程仍能读到这批 pid）；
/// 阶段 2 逐 pid **锚定核验**（R39-02：进程句柄把 argv 查询与创建时间读
/// 取绑定到同一实例），任务只持有自有输入——迟到只丢弃输入。发布仍在
/// 任务**按时返回**后（此刻 transport 存活）。核验通过 = argv 确认持有
///（known 集合不再当连接授权）；全部监听者被明确否认或无监听 = 明确失
/// 效（Stale，调用方重建）；查询失败/无法排除 = 可重试错误。
#[cfg(windows)]
async fn ensure_port_ownership(
    transport: &HeadlessChromiumTransport,
    port: u16,
) -> Result<Option<PortGate>, String> {
    // —— 阶段 1：端口快照（自有输入）。
    let capture = tokio::task::spawn_blocking(move || capture_port_owner(port));
    let listeners = match tokio::time::timeout(Duration::from_secs(10), capture).await {
        Ok(Ok(Ok(Some(listeners)))) => listeners,
        // 无监听：明确失效（浏览器已退，连接必然失败）。
        Ok(Ok(Ok(None))) => return Ok(None),
        // 查询失败：无正向证据（可重试，不据此失效/放行）。
        _ => {
            return Err("浏览器调试端口归属无法确认（可能已被其它进程接管），请重试".to_string());
        }
    };
    // 快照先登记（R39-04）：未排除即登记成线索。
    for (pid, _) in &listeners {
        transport.register_listener_clue(*pid);
    }
    // —— 阶段 2：逐 pid 锚定核验（自有输入；迟到只丢弃输入）。
    let profile = transport.profile_dir.clone();
    let pids: Vec<u32> = listeners.iter().map(|(pid, _)| *pid).collect();
    let job = tokio::task::spawn_blocking(move || {
        let mut confirmed: Vec<((String, u32), i64)> = Vec::new();
        let mut unrelated: Vec<u32> = Vec::new();
        let mut unresolved: Vec<u32> = Vec::new();
        for pid in pids {
            match verify_pid_holds_profile_anchored(pid, &profile) {
                Ok(Some((holder, creation))) => confirmed.push((holder, creation)),
                // 明确否认（含历史 pid 被无关进程占用）。
                Ok(None) => unrelated.push(pid),
                // 命令行不可读/身份无法锚定/查询失败：无法排除。
                Err(_) => unresolved.push(pid),
            }
        }
        (confirmed, unrelated, unresolved)
    });
    match tokio::time::timeout(Duration::from_secs(10), job).await {
        // 任务按时返回（R38-01）：此刻 &transport 仍存活，在这里发布核验
        // 数据——迟到的任务只丢弃自有输入，不再触达对象。
        Ok(Ok((confirmed, unrelated, unresolved))) => {
            if !confirmed.is_empty() {
                let holders: Vec<(String, u32)> =
                    confirmed.iter().map(|(holder, _)| holder.clone()).collect();
                transport.record_holders(&transport.profile_dir, &holders, false);
            }
            if let Ok(mut guard) = transport.listener_pids.lock() {
                // 确认持有的转入持有者表（上面），明确无关的移除；无法排
                // 除的保留线索（关闭时核验）。
                for pid in unrelated
                    .iter()
                    .copied()
                    .chain(confirmed.iter().map(|(holder, _)| holder.1))
                {
                    guard.retain(|clue| *clue != pid);
                }
            }
            if !unresolved.is_empty() {
                return Err(
                    "浏览器调试端口归属无法确认（可能已被其它进程接管），请重试".to_string()
                );
            }
            if confirmed.is_empty() {
                // 全部监听者都被明确否认：端口已被其它进程接管 → 明确失效。
                return Ok(None);
            }
            // (pid, 创建时间) 绑定（R39-02）：连接门认人用；同一句柄锚定
            // 的创建时间与 argv 证据来自同一实例。
            let fresh: Vec<(u32, i64)> = confirmed
                .iter()
                .map(|(holder, creation)| (holder.1, *creation))
                .collect();
            Ok(Some(PortGate {
                profile: transport.profile_dir.clone(),
                fresh,
            }))
        }
        // 阶段 2 超时/丢弃（R39-04）：线索已在阶段 1 登记——保留（关闭时
        // 核验），本次可重试。
        _ => Err("浏览器调试端口归属无法确认（可能已被其它进程接管），请重试".to_string()),
    }
}

#[cfg(not(windows))]
async fn ensure_port_ownership(
    _transport: &HeadlessChromiumTransport,
    _port: u16,
) -> Result<Option<PortGate>, String> {
    // 非 Windows 无端口归属核验：恒放行（交给 /proc / ps 的查杀与只读复核）。
    Ok(Some(PortGate::passthrough()))
}

#[async_trait::async_trait]
impl DevtoolsTransport for HeadlessChromiumTransport {
    async fn connect(&self) -> Result<(RawStream, String), String> {
        // 关闭后的实例不允许重建连接（R22-02）。
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("浏览器实例已关闭".to_string());
        }
        let mut guard = self.inner.lock().await;
        if self.bind_login_page {
            if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("登录浏览器已关闭".to_string());
            }
            if guard.is_none() {
                *guard = Some(self.launch().await?);
            }
            if let Some(run) = guard.as_mut() {
                return self.connect_login_page(run).await;
            }
            return Err("登录浏览器尚未启动".to_string());
        }
        if let Some(run) = guard.as_ref() {
            let endpoint = run.endpoint.clone();
            // 复用缓存端点前核对归属（R37-02/R38-03/R38-04）：原浏览器可能
            // 已退出且端口被另一会话接管（新监听者同样能提供可用页面
            // target）。核验区分三种结局：Confirmed（连接门可用）、Stale
            //（明确失效 → 清缓存重建）、Err（查询未决 → 可重试，不拨号）。
            let mut gate: Option<PortGate> = None;
            let mut stale = false;
            if let Some(port) = Self::endpoint_port(&endpoint) {
                match ensure_port_ownership(self, port).await {
                    Ok(Some(found)) => gate = Some(found),
                    Ok(None) => stale = true,
                    Err(_) => {
                        return Err("浏览器调试端口归属无法确认（可能已被其它进程接管），请重试"
                            .to_string());
                    }
                }
            }
            if stale {
                // 缓存端点已明确失效（R38-04）：清缓存并按原有重连路径重建。
                tracing::warn!("无头浏览器连接失效（调试端口已无归属监听），重新拉起");
                guard.take();
                // 只清理**本 profile** 的实例（R22-06）：全局清理会连带关掉
                // 并存的登录/验证码/其它共享浏览器。
                kill_headless_for_profile(&self.profile_dir, &self.exe_identities());
            } else {
                match Self::try_connect_page(&endpoint, gate.as_ref(), Some(self)).await {
                    Ok(pair) => return Ok(pair),
                    // 查询未决（R39-03）：缓存端点保留（下次 connect 重新复
                    // 核），不关停、不重建；本次不交付数据。
                    Err(TryConnectError::Pending(error)) => {
                        tracing::warn!("无头浏览器连接核对未决（{error}），保留端点稍后重试");
                        return Err("浏览器调试端口归属暂时无法确认，请重试".to_string());
                    }
                    Err(TryConnectError::Definite(error)) | Err(TryConnectError::Other(error)) => {
                        tracing::warn!("无头浏览器连接失效（{error}），重新拉起");
                        guard.take();
                        kill_headless_for_profile(&self.profile_dir, &self.exe_identities());
                    }
                }
            }
        }
        let run = match self.launch().await {
            Ok(run) => run,
            Err(error) => {
                // 未创建任何进程的启动错误（如未安装浏览器）：直接传回原始
                // 原因（R30-07）——清杀/重置帮不上忙，也不该改写诊断。
                if Self::launch_created_nothing(&error) {
                    return Err(error);
                }
                // 旧启动任务可能仍在收尾（外层超时只取消了调用，R24-02）：
                // 目录重置/重试必须等它真正结束，否则会清掉它正在使用的 profile。
                if !wait_launch_finished(&self.profile_dir, Duration::from_secs(3)).await {
                    return Err("浏览器启动仍在收尾，请稍后重试".to_string());
                }
                // profile 被上一次崩溃的孤儿实例锁住时 Edge 会秒退（exit 21）；
                // profile 半删除损坏时则静默卡死。清孤儿 → 重置 → 重试一次；
                // 重置的删目录同样要求退净证据（R29-07/R30-07）：Windows 以
                // 判活为准（持有者核验失败按 Unknown 保留）；非 Windows 无可靠
                // 命令行探测——保留直接重置的重试路径（/proc/ps 查杀可信）。
                tracing::warn!("无头浏览器启动失败（{error}），清孤儿并重置 profile 后重试");
                let exes = self.exe_identities();
                kill_headless_for_profile(&self.profile_dir, &exes);
                kill_orphans_holding_profile(&self.profile_dir, false, &exes);
                #[cfg(windows)]
                {
                    if self.liveness_verified(&self.profile_dir) != ProfileLiveness::Dead {
                        return Err("浏览器启动仍在收尾或无法确认退出，请稍后重试".to_string());
                    }
                }
                // 非 Windows（R31-08）：/proc/ps 查杀是尽力的——删目录前确认
                // 确实没有持有者（枚举失败 = 无法证明退出 = 保留目录）。
                #[cfg(not(windows))]
                {
                    if profile_still_held(std::slice::from_ref(&self.profile_dir)) {
                        return Err("浏览器启动仍在收尾或无法确认退出，请稍后重试".to_string());
                    }
                }
                let _ = tokio::fs::remove_dir_all(&self.profile_dir).await;
                self.launch().await?
            }
        };
        // 首次连接前核对归属（R37-02/R38-04）：启动核验只证 profile 持有，
        // 不证当前端口仍归本浏览器。首连即失效（Stale）= 刚拉起的端口已无
        // 归属监听 → 可重试错误，下一次 connect 走 launch 重建（guard 从未
        // 写入，天然重建）。
        let first_gate = match Self::endpoint_port(&run.endpoint) {
            Some(port) => match ensure_port_ownership(self, port).await {
                Ok(Some(gate)) => Some(gate),
                Ok(None) => {
                    return Err("浏览器调试端口已被其它进程占用或已退出，请重试".to_string());
                }
                // 查询未决（R40-02）：已启动端点先入缓存（下次 connect 经
                // 缓存路径重新复核），不丢失、不重新 launch。
                Err(_) => {
                    *guard = Some(run);
                    return Err(
                        "浏览器调试端口归属无法确认（可能已被其它进程接管），请重试".to_string()
                    );
                }
            },
            None => None,
        };
        match Self::try_connect_page(&run.endpoint, first_gate.as_ref(), Some(self)).await {
            Ok(pair) => {
                *guard = Some(run);
                Ok(pair)
            }
            // 查询未决（R39-03）：已启动端点保留缓存供下一次复核，本次可重试。
            Err(TryConnectError::Pending(error)) => {
                tracing::warn!("无头浏览器连接核对未决（{error}），保留端点稍后重试");
                *guard = Some(run);
                Err("浏览器调试端口归属暂时无法确认，请重试".to_string())
            }
            Err(TryConnectError::Definite(error)) | Err(TryConnectError::Other(error)) => {
                Err(error)
            }
        }
    }

    async fn shutdown(&self) -> Result<(), String> {
        if self.permanent {
            // 临时实例（R22-02）：关闭位永久，迟到导航/求值无法重建连接。
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        {
            let mut guard = self.inner.lock().await;
            guard.take(); // 清 endpoint
        }
        // 关闭与启动共享取消状态（R24-02）：在途启动收到取消后不会再创建浏览器；
        // 已创建的 child 由任务自己关停并确认退出，这里再等它真正结束。
        launching_cancel(&self.profile_dir);
        // 等待已开始的启动交接（R23-03）：最多 3s；期间拉起的进程由 launch 的
        // closed 复核负责杀掉，这里只保证不会在它之前宣布退出。
        for _ in 0..30 {
            if !is_launching(&self.profile_dir) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        if self.permanent && is_launching(&self.profile_dir) {
            return Err("浏览器仍在启动中，未能确认退出".to_string());
        }
        // 只关**本 profile** 的进程（R21-04）：同机并存的登录/验证码/浏览器
        // 会话各有独立 profile，互不连带。
        let exes = self.exe_identities();
        kill_headless_for_profile(&self.profile_dir, &exes);
        // 退出见证（R22-02）：目录消失/调用过 kill 都不等于进程已退出。
        // 持有者核验失败时 Dead 降级 Unknown（R30-06）。
        #[cfg(windows)]
        let liveness = self.liveness_verified(&self.profile_dir);
        #[cfg(not(windows))]
        let liveness = headless_profile_liveness(&self.profile_dir, &exes);
        if self.permanent && liveness != ProfileLiveness::Dead {
            return Err("浏览器进程仍在运行或无法确认退出".to_string());
        }
        // 共享实例（R23-06）：关闭后必须仍可重建（browser_close / 形态切换契约）；
        // 非 Windows 探测恒为 Unknown，不能因此永久失败。
        Ok(())
    }

    fn screenshot_dir(&self) -> std::path::PathBuf {
        self.screenshot_dir.clone()
    }

    async fn capture_screenshot(
        &self,
        session: &Session,
        dest: &std::path::Path,
    ) -> Result<String, String> {
        capture_screenshot_via_cdp(session, dest).await?;
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(format!(
            "已截图：browser/{name}（工作区内，可用 read 读取）"
        ))
    }
}

// ---------------------------------------------------------------------------
// 共享内核：CdpBrowser
// ---------------------------------------------------------------------------

/// CDP 浏览器共享内核（browser_* 工具面共用）。
/// CDP 读取到的一条 cookie（登录提取用；值只在宿主内流转，不写日志）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct CookieRecord {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub http_only: bool,
    pub secure: bool,
    pub expires: f64,
}

pub struct CdpBrowser {
    transport: Arc<dyn DevtoolsTransport>,
    session: AsyncMutex<Option<Session>>,
    /// 操作互斥：浏览器是进程级单例（对话 turn / cron turn 可能并发调工具），
    /// 「导航→等加载→提取」这类多步事务必须整体串行，否则两个并发取页会互相
    /// 覆盖页面、各自提取到对方的 URL。Arc 包装：browser_extract 的清理任务
    /// 需要 'static 的锁句柄（见 evaluate）。
    op: Arc<AsyncMutex<()>>,
    /// 会话 UA 的事件词汇判定：true = 移动端（Android UA → 合成手势 + JS
    /// 兜底 + 逐字符键盘事件），false = 桌面（鼠标/滚轮）。会话建立时由
    /// humanize 的 UA 读取更新（UA 是会话级覆写，词汇必须同源）。
    mobile_input: std::sync::atomic::AtomicBool,
}

/// park 过码等待：页面恢复轮询间隔。
const PARK_POLL_INTERVAL: Duration = Duration::from_millis(1500);
/// park 过码等待总超时（到点标注返回，agent 指引报告用户并停止重试）。
const PARK_TIMEOUT: Duration = Duration::from_secs(180);

/// park 等待的结局。
enum ParkOutcome {
    /// 页面已离开风控页（用户过码或 reCAPTCHA 自动放行），携带等待秒数与
    /// 恢复页的重新提取结果。
    Recovered(u64, PagePayload),
    /// 超时未恢复：带当前（风控）页的提取结果。
    Timeout(PagePayload),
    /// 连接断开：悬浮窗「关闭会话」销毁了 WebView。
    Cancelled,
}

/// sweep 结局（换链兜底的自动选取裁决，codex 设计评审 Fix3）。
enum SweepOutcome {
    /// 唯一胜者（或胜者包含次者），已完成换链登记。
    Adopted,
    /// 多个互不包含、面积相当的合格容器——歧义，不自动选取。
    Ambiguous,
    /// 无合格容器。
    None,
}

impl CdpBrowser {
    pub fn new(transport: Arc<dyn DevtoolsTransport>) -> Self {
        CdpBrowser {
            transport,
            session: AsyncMutex::new(None),
            op: Arc::new(AsyncMutex::new(())),
            mobile_input: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// 取（必要时重建）连接。断开自动重连——内核实例仍在，重连不重建。
    async fn session(&self) -> Result<Session, String> {
        let mut guard = self.session.lock().await;
        if let Some(existing) = guard.as_ref() {
            if !existing.tx.is_closed() {
                return Ok(existing.clone());
            }
            *guard = None;
        }
        let (raw_stream, target) = self.transport.connect().await?;
        let ws = ws_over(raw_stream, &target).await?;
        let (tx, rx) = mpsc::channel(64);
        let (load_tx, load_rx) = watch::channel(0u64);
        tokio::spawn(run_connection(ws, rx, load_tx));
        let session = Session { tx, load_rx };
        session
            .call("Page.enable", json!({}), Duration::from_secs(10))
            .await?;
        session
            .call(
                "Fetch.enable",
                json!({ "patterns": fetch_patterns() }),
                Duration::from_secs(10),
            )
            .await?;
        let mobile = humanize_session(&session).await;
        self.mobile_input
            .store(mobile, std::sync::atomic::Ordering::Relaxed);
        // 视口一致性：老 WebView 的 app-context 度量把 CSS 视口折成非标准值
        // （真机实测 480/1440，真手机上不可能出现）。用设备真实 Display 的
        // CSS 视口钉住渲染器（mobile=true 同时启用移动视口语义），Playwright
        // 同款机制；失败仅记日志（总比 1702×3189 的矛盾视口好）。
        if let Some((w, h, dpr)) = self.transport.device_metrics() {
            if let Err(error) = session
                .call(
                    "Emulation.setDeviceMetricsOverride",
                    json!({
                        "width": w, "height": h,
                        "deviceScaleFactor": dpr, "mobile": true,
                    }),
                    Duration::from_secs(10),
                )
                .await
            {
                tracing::warn!("CDP 拟人化：视口覆写失败（沿用内核视口）: {error}");
            } else {
                tracing::info!(w, h, dpr, "CDP 拟人化：渲染视口已钉住（设备真实值）");
            }
        }
        *guard = Some(session.clone());
        Ok(session)
    }

    /// 建立（或复用）共享会话：连接 + 拟人化 + 视口钉住。桌面「打开浏览器」
    /// 立即拉起可见窗口用；失败原样上抛。
    pub async fn ensure_session(&self) -> Result<(), String> {
        self.session().await.map(|_| ())
    }

    /// 导航公共段：Page.navigate → 等 loadEventFired → 静置 800ms。
    /// `referrer` 是来源页 URL：CDP 命令式导航没有 initiator，请求不带
    /// Referer 头、document.referrer 为空（等价地址栏直达）；站内跳转传
    /// 上一页 URL 才像真人点链。None = 与现状相同的无 referrer 直达。
    async fn navigate_wait(
        &self,
        url: &str,
        referrer: Option<&str>,
        load_timeout: Duration,
    ) -> Result<Session, String> {
        let session = self.session().await?;
        let pre = *session.load_rx.borrow();
        let mut params = json!({ "url": url });
        if let Some(from) = referrer {
            params["referrer"] = json!(from);
        }
        session
            .call("Page.navigate", params, Duration::from_secs(20))
            .await?;
        session.wait_load(pre, load_timeout).await?;
        tokio::time::sleep(Duration::from_millis(800)).await;
        Ok(session)
    }

    /// EXTRACT_JS 提取当前页面（正文 + SERP 结果 + 风控/同意页检测标注）。
    async fn extract_page(&self, session: &Session) -> Result<PagePayload, String> {
        let reply = session
            .call(
                "Runtime.evaluate",
                json!({ "expression": EXTRACT_JS, "returnByValue": true }),
                Duration::from_secs(15),
            )
            .await?;
        let value = evaluate_string(&reply)?;
        serde_json::from_str(&value).map_err(|e| format!("解析页面提取结果失败: {e}"))
    }

    /// 打开 URL 并等加载完成，返回页面提取结果（正文 + SERP 结果 +
    /// Google 风控页/同意页检测标注）。命中风控页进入 park 等待（见模块注释）。
    /// `referrer` 语义见 [`Self::navigate_wait`]。
    pub async fn navigate_and_extract(
        &self,
        url: &str,
        referrer: Option<&str>,
    ) -> Result<PagePayload, String> {
        let _op = self.op.lock().await;
        let session = self
            .navigate_wait(url, referrer, Duration::from_secs(40))
            .await?;
        let mut payload = self.extract_page(&session).await?;
        if payload.blocked.contains("CAPTCHA") {
            // 单点通知（通知+悬浮窗展开失败只记日志，park 照常等待）。
            self.transport.notify_captcha(&payload.url).await;
            match self.park_until_recovered(&session).await {
                ParkOutcome::Recovered(waited, recovered) => {
                    payload = recovered;
                    payload.park_note = format!("已通过人工过码（等待 {waited} 秒），页面已恢复。");
                }
                ParkOutcome::Timeout(captcha_page) => {
                    payload = captcha_page;
                    payload.park_note = format!(
                        "已通知用户人工过码，但等待 {} 秒仍未通过——向用户报告，不要立刻重试（重复触发会加重出口 IP 封锁）。",
                        PARK_TIMEOUT.as_secs()
                    );
                }
                ParkOutcome::Cancelled => {
                    return Err(
                        "用户在悬浮窗关闭了浏览器会话（过码取消）；下次任一 browser_* 调用会自动重建会话。"
                            .to_string(),
                    )
                }
            }
        }
        Ok(payload)
    }

    /// park/long-poll：风控页命中后的等待循环。三臂竞争——1.5s 轮询探针
    /// （页面恢复即重新提取返回）/ 180s 总超时 / 连接断开（悬浮窗「关闭会话」
    /// → WebView 销毁 → DevTools socket 失效 → manager 退出）。轮询是只读
    /// evaluate，与用户在悬浮窗里的手动操作互不冲突。
    async fn park_until_recovered(&self, session: &Session) -> ParkOutcome {
        let started = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + PARK_TIMEOUT;
        loop {
            let tick = tokio::time::sleep(PARK_POLL_INTERVAL);
            tokio::select! {
                _ = tick => {
                    if session.tx.is_closed() {
                        return ParkOutcome::Cancelled;
                    }
                    match self.captcha_probe(session).await {
                        Ok(still_captcha) if !still_captcha => {
                            let waited = started.elapsed().as_secs();
                            // 恢复确认：重新提取成功才算恢复——探针与提取之间
                            // 页面可能再跳转；暂态失败继续轮询下一拍，断连报取消，
                            // 绝不把提取失败伪装成「已通过人工过码」的空结果。
                            match self.extract_page(session).await {
                                Ok(recovered) => {
                                    return ParkOutcome::Recovered(waited, recovered);
                                }
                                Err(error) => {
                                    if session.tx.is_closed() || error.contains("已断开") {
                                        return ParkOutcome::Cancelled;
                                    }
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(error) => {
                            // 连接已断（关闭会话）→ 取消；页面跳转瞬间的单次
                            // evaluate 失败不构成取消，继续等下一拍。
                            if session.tx.is_closed() || error.contains("已断开") {
                                return ParkOutcome::Cancelled;
                            }
                        }
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let payload = self.extract_page(session).await.unwrap_or_default();
                    return ParkOutcome::Timeout(payload);
                }
                _ = session.tx.closed() => {
                    return ParkOutcome::Cancelled;
                }
            }
        }
    }

    /// 风控探针（PAGE_INFO_JS 轻量读取；true = 仍在风控/同意页）。
    async fn captcha_probe(&self, session: &Session) -> Result<bool, String> {
        let reply = session
            .call(
                "Runtime.evaluate",
                json!({ "expression": PAGE_INFO_JS, "returnByValue": true }),
                Duration::from_secs(3),
            )
            .await?;
        let value = evaluate_string(&reply)?;
        let parsed: Value = serde_json::from_str(&value).map_err(|e| format!("{e}"))?;
        Ok(parsed
            .get("blocked")
            .and_then(Value::as_str)
            .is_some_and(|blocked| blocked.contains("CAPTCHA")))
    }

    /// 媒体资源清单（MEDIA_JS 提取；只读，不导航）。
    pub async fn extract_media(&self) -> Result<String, String> {
        let _op = self.op.lock().await;
        let session = self.session().await?;
        let reply = session
            .call(
                "Runtime.evaluate",
                json!({ "expression": MEDIA_JS, "returnByValue": true }),
                Duration::from_secs(15),
            )
            .await?;
        let value = evaluate_string(&reply)?;
        let parsed: Value = serde_json::from_str(&value).map_err(|e| format!("{e}"))?;
        if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(parsed
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("媒体提取失败")
                .to_string());
        }
        Ok(parsed
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("页面未发现可提取的图片/视频")
            .to_string())
    }

    /// 紧凑可交互元素清单（每项带 ref，供 browser_click / browser_type 定位）。
    pub async fn snapshot(&self) -> Result<String, String> {
        let _op = self.op.lock().await;
        let session = self.session().await?;
        let reply = session
            .call(
                "Runtime.evaluate",
                json!({ "expression": SNAPSHOT_JS, "returnByValue": true }),
                Duration::from_secs(15),
            )
            .await?;
        let value = evaluate_string(&reply)?;
        let parsed: Value = serde_json::from_str(&value).map_err(|e| format!("{e}"))?;
        let text = parsed
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if parsed.get("ok").and_then(Value::as_bool) != Some(true) && text.is_empty() {
            return Err("页面快照失败".to_string());
        }
        // ok=false（无可交互元素）不是故障：把 JS 侧的页面说明如实带给模型，
        // 笼统的「页面快照失败」会把它推向误判；盲区提示两种形态都附。
        Ok(append_snapshot_hint(
            text,
            parsed.get("non_interactive").and_then(Value::as_u64),
        ))
    }

    /// 结构化提取（browser_extract）：只读 DOM 采集原语——按选择器枚举元素，
    /// 读取 id、指定属性与去空白 innerText。JS 模板固定、在 Rust 侧拼装，模型
    /// 只传选择器/属性名/skip/条数，不注入可执行 JS，从构造上保证只读（codex
    /// review 2026-10-20 四轮：任意 JS 求值的"只读"无法用黑名单穷尽，约束
    /// 接口才是正解）。querySelectorAll 的选择器参数不具执行能力。
    /// skip：跳过前 N 个匹配——无限滚动页保留早先卡片，固定窗口会恒取同一批，
    /// 由调用方按已采集条数推进窗口（codex review 2026-10-20）。
    /// 取消安全：预提交（抢 op 锁 + 建会话）在外层 future 内，/cancel drop 即
    /// 放弃，排队中的提取不会稍后偷跑；提交后移交 OwnedMutexGuard 进
    /// detached worker，求值与超时清理（terminateExecution + no-op 吸收）必然
    /// 持锁跑完，不与其他浏览器操作交错。
    pub async fn extract(
        self: Arc<Self>,
        selector: &str,
        attributes: &[String],
        skip: usize,
        limit: usize,
    ) -> Result<String, String> {
        let selector = selector.trim();
        if selector.is_empty() {
            return Err("selector 不能为空".to_string());
        }
        let limit = limit.clamp(1, 200);
        let selector_json = serde_json::to_string(selector).unwrap_or_default();
        // 保留名拒绝：调用方传 "text"/"id" 会覆盖模板内建字段（codex review
        // 2026-10-20）。
        let attributes: Vec<String> = attributes
            .iter()
            .filter(|a| a.as_str() != "text" && a.as_str() != "id")
            .take(8)
            .cloned()
            .collect();
        let attrs_json = serde_json::to_string(&attributes).unwrap_or_default();
        let script = format!(
            r#"(function(){{
var out=[];
var els=document.querySelectorAll({selector_json});
var attrs={attrs_json};
for(var i={skip};i<els.length&&out.length<{limit};i++){{
var el=els[i];
// 截断按 Unicode 码点（Array.from）而非 UTF-16 单元——slice 劈开代理对会产生
// 孤立代理，JSON.stringify 后 serde_json 拒解析（codex review 2026-10-20）。
var cps=function(s,n){{var a=Array.from(s);return a.length>n?a.slice(0,n).join(''):s;}};
var item={{id:cps(el.id||'',64),text:cps((el.innerText||'').replace(/\s+/g,' ').trim(),300)}};
for(var j=0;j<attrs.length;j++){{item[attrs[j]]=cps(el.getAttribute(attrs[j])||'',300);}}
out.push(item);
}}
return JSON.stringify({{count:out.length,total:els.length,skip:{skip},items:out}});
}})()"#
        );
        // 预提交阶段（抢 op 锁 + 建会话）放在外层、可取消：turn /cancel drop
        // 本 future 时直接放弃，不会稍后被排队执行。
        let op_guard = self.op.clone().lock_owned().await;
        let session = self.session().await?;
        // 提交后的清理必须强保证：移交 OwnedMutexGuard 进 detached worker——
        // 即使本 future 被 drop，worker 也会持锁跑完求值与清理。
        let worker = tokio::spawn(async move {
            let _op = op_guard;
            let reply = match session
                .call(
                    "Runtime.evaluate",
                    json!({
                        "expression": script,
                        "returnByValue": true
                    }),
                    Duration::from_secs(15),
                )
                .await
            {
                Ok(reply) => reply,
                Err(error) => {
                    // 超时只是本端放弃等待：渲染进程里的脚本仍在跑，会一直阻塞
                    // 共享 WebView——显式终止当前执行；再跑一个 no-op 吸收可能
                    // 挂起的终止状态。固定脚本无延迟回调，terminate 即恢复。
                    if error.starts_with("CDP 命令 Runtime.evaluate 超时") {
                        let _ = session
                            .call(
                                "Runtime.terminateExecution",
                                json!({}),
                                Duration::from_secs(3),
                            )
                            .await;
                        let _ = session
                            .call(
                                "Runtime.evaluate",
                                json!({ "expression": "0", "returnByValue": true }),
                                Duration::from_secs(3),
                            )
                            .await;
                    }
                    return Err(error);
                }
            };
            if let Some(exception) = reply.get("exceptionDetails") {
                let text = exception
                    .get("exception")
                    .and_then(|e| e.get("description"))
                    .and_then(Value::as_str)
                    .or_else(|| exception.get("text").and_then(Value::as_str))
                    .unwrap_or("未知脚本异常");
                return Err(format!("页面脚本异常: {}", single_line(text)));
            }
            // 预算内截断：解析后从尾部丢完整条目，保证返回恒为合法 JSON——
            // 文本级 truncate 会把对象拦腰截断（codex review 2026-10-20）。
            const BUDGET: usize = 40_000;
            let value = match reply.get("result").and_then(|r| r.get("value")) {
                Some(Value::String(s)) => {
                    serde_json::from_str::<Value>(s).unwrap_or_else(|_| Value::String(s.clone()))
                }
                // Null/缺失须排在 Some(other) 之前，否则 Null 被通配臂吞掉（不可达）。
                Some(Value::Null) | None => Value::Null,
                Some(other) => other.clone(),
            };
            if value.get("items").and_then(Value::as_array).is_some() {
                let mut value = value;
                while serde_json::to_string(&value).unwrap_or_default().len() > BUDGET {
                    let Some(items) = value.get_mut("items").and_then(Value::as_array_mut) else {
                        break;
                    };
                    if items.len() <= 1 {
                        break;
                    }
                    items.pop();
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert("truncated".to_string(), Value::Bool(true));
                    }
                }
                // 丢尾后重算 count：调用方按 items.length 推进 skip，count 与
                // 返回条目不一致会让它静默跳过被丢弃的卡片（codex review
                // 2026-10-20）。
                let retained = value
                    .get("items")
                    .and_then(Value::as_array)
                    .map(|items| items.len())
                    .unwrap_or(0);
                if let Some(obj) = value.as_object_mut() {
                    obj.insert("count".to_string(), serde_json::json!(retained));
                }
                let text = serde_json::to_string(&value).unwrap_or_default();
                return Ok(text);
            }
            let text = match reply.get("result").and_then(|r| r.get("value")) {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Null) | None => "页面脚本无返回值".to_string(),
                Some(other) => serde_json::to_string(other).unwrap_or_default(),
            };
            Ok(truncate_chars(&text, 40_000))
        });
        match worker.await {
            Ok(result) => result,
            Err(join_error) => Err(format!("extract worker: {join_error}")),
        }
    }

    /// 点按 ref 元素。事件词汇随会话 UA 与挂载态分流（真机 vivo WebView83
    /// 实测）：移动端 attached（面板展开、合成器活跃）走
    /// `Input.synthesizeTapGesture` 合成手势（真实手势管线 → trusted click，
    /// 0.2s ack）；离屏（面板收起）注入点击在本机无效或超时，走页内 JS
    /// click（isTrusted=false，页面理论可辨别——离屏态这是唯一可靠通路）；
    /// 桌面保持鼠标词汇——点按前先落两步鼠标移动（目标附近小偏移 → 目标
    /// 中心），按下与抬起之间随机静置——反爬会查“零轨迹瞬移 + 恒定间隔”的
    /// 点按。合成手势超时沿用触摸超时语义：事件可能已送达，**不得**重放
    /// （会二次执行动作：误下单/误跳转），只上报歧义让 agent 复核。
    pub async fn click(&self, r: u32) -> Result<String, String> {
        let _op = self.op.lock().await;
        let session = self.session().await?;
        // 单次 evaluate 同时完成「定位 + 零尺寸判定 + （零尺寸时）页内点击」：
        // 两次查询之间页面可能重渲染导致目标变化（codex 设计评审 Fix1）。
        // 返回分流：coords = 可见元素中心（走坐标注入）；js_click = 零尺寸已按
        // 引用触发页内点击；missing = 引用失效。
        let resolution_js = format!(
            "(function(ref){{var el=document.querySelector('[data-rclaw-ref=\"'+ref+'\"]');\
             if(!el)return JSON.stringify({{mode:'missing'}});\
             el.scrollIntoView({{block:'center'}});\
             var box=el.getBoundingClientRect();\
             if(box.width===0&&box.height===0){{\
             if(typeof el.click==='function'){{el.click();}}\
             else{{el.dispatchEvent(new MouseEvent('click',{{bubbles:true,cancelable:true}}));}}\
             return JSON.stringify({{mode:'js_click'}});}}\
             return JSON.stringify({{mode:'coords',x:Math.round(box.left+box.width/2),y:Math.round(box.top+box.height/2)}});}})({r})"
        );
        let resolution_reply = session
            .call(
                "Runtime.evaluate",
                json!({ "expression": resolution_js, "returnByValue": true }),
                Duration::from_secs(10),
            )
            .await?;
        let resolution: Value = serde_json::from_str(&evaluate_string(&resolution_reply)?)
            .map_err(|e| format!("{e}"))?;
        let (x, y) = match resolution.get("mode").and_then(Value::as_str) {
            Some("js_click") => {
                // 零尺寸元素：坐标注入无法命中（无坐标可注入、可能误触别处），已按
                // 元素身份直接触发页内点击。是否真正生效（如触发懒加载楼层渲染）
                // 由调用方快照核实——不作为硬错误，避免把「元素折叠了」变成死路。
                tokio::time::sleep(Duration::from_millis(600)).await;
                let info = self.page_info(&session).await?;
                return Ok(format!(
                    "已尝试页内点击 [ref {r}]（元素零尺寸：坐标注入无法命中，已按引用直接触发；\
                     效果待快照核实）。\n{}",
                    format_report(&info)
                ));
            }
            Some("missing") => {
                return Err("引用不存在（页面可能已跳转，请重新 browser_snapshot）".to_string());
            }
            _ => (
                resolution.get("x").and_then(Value::as_i64).unwrap_or(0),
                resolution.get("y").and_then(Value::as_i64).unwrap_or(0),
            ),
        };
        let mobile = self.mobile_input.load(std::sync::atomic::Ordering::Relaxed);
        let mut note = String::new();
        if mobile {
            let attached = self.transport.overlay_attached().await;
            let mut clicked = false;
            if attached {
                match session
                    .call(
                        "Input.synthesizeTapGesture",
                        json!({ "x": x, "y": y }),
                        Duration::from_secs(15),
                    )
                    .await
                {
                    Ok(_) => clicked = true,
                    Err(error) => {
                        if error.contains("超时") {
                            return Err(format!(
                                "点击已派发但未确认生效（合成手势超时）——不要重放，\
                                 请用 browser_snapshot 核实页面状态后再决定是否重试: {error}"
                            ));
                        }
                        note = format!("（合成手势点击失败: {error}，已改用页内点击）");
                    }
                }
            } else {
                note = "（面板收起：本机离屏态注入点击无效果，已用页内点击）".to_string();
            }
            if !clicked {
                self.js_click(&session, r).await?;
            }
        } else {
            for (mx, my) in [(x + jitter(-24, 24), y + jitter(-18, 18)), (x, y)] {
                session
                    .call(
                        "Input.dispatchMouseEvent",
                        json!({ "type": "mouseMoved", "x": mx, "y": my }),
                        Duration::from_secs(10),
                    )
                    .await?;
            }
            for kind in ["mousePressed", "mouseReleased"] {
                session
                    .call(
                        "Input.dispatchMouseEvent",
                        json!({
                            "type": kind, "x": x, "y": y,
                            "button": "left", "buttons": 1, "clickCount": 1,
                        }),
                        Duration::from_secs(10),
                    )
                    .await?;
                if kind == "mousePressed" {
                    tokio::time::sleep(Duration::from_millis(jitter(50, 140) as u64)).await;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
        let info = self.page_info(&session).await?;
        Ok(format!(
            "已在 ({x},{y}) 点按 [ref {r}]。{note}\n{}",
            format_report(&info)
        ))
    }

    /// 聚焦 ref 输入框并输入文本（先清空）。事件词汇随会话 UA：移动端逐字符
    /// `Input.dispatchKeyEvent`（keyDown 带 text → Chromium 合成 keypress +
    /// input + keyUp 完整键盘事件流；`insertText` 只有 input 事件，是已知
    /// 自动化特征），单字符派发失败回退 `insertText`；桌面保持 IME 通路
    /// `insertText`（桌面真人键盘场景反爬不查 key 流，且 IME 通路对中文最稳）。
    pub async fn type_text(&self, r: u32, text: &str) -> Result<String, String> {
        let _op = self.op.lock().await;
        let session = self.session().await?;
        let (x, y) = self.element_center(&session, r).await?;
        // 下拉框（select）分支：对 select 的「输入」语义是选中含指定文本的
        // 选项（登录页国家区号等）。触摸 tap 会弹原生选择器阻塞流程，
        // clear+逐字符键盘对 select 也无意义——都不做，直接 JS 选中并派发
        // input/change。【必须用原生 value setter 赋值】：selectedIndex 直接
        // 赋值绕过 React/Angular 的值跟踪——事件被去重、页面状态与原生控件
        // 绘制的标签都不刷新（真机淘宝登录页实测：select 停在 +86、页面状态
        // +1，selectedIndex 法后可见区号仍是 +1；原生 setter + change 才真正
        // 同步）。setter 按 value 落首个匹配项，重复 value 的选项随后按索引
        // 校正。changed=false（本就停在目标项）时页面可见状态不可信，须
        // 截图目检——Rust 侧返回文案会提醒。
        let select_check = session
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": format!(
                        "(function(ref){{var el=document.querySelector('[data-rclaw-ref=\"'+ref+'\"]');return el?(el.tagName==='SELECT'?'SELECT':'OTHER'):'MISSING';}})({r})"
                    ),
                    "returnByValue": true
                }),
                Duration::from_secs(10),
            )
            .await;
        if let Ok(reply) = &select_check {
            if evaluate_string(reply)? == "SELECT" {
                let select_js = format!(
                    "(function(ref,text){{var el=document.querySelector('[data-rclaw-ref=\"'+ref+'\"]');if(!el)return JSON.stringify({{ok:false,error:'引用不存在（页面可能已跳转，请重新 browser_snapshot）'}});var t=text.toLowerCase();var best=-1;for(var i=0;i<el.options.length;i++){{var hay=((el.options[i].text||'')+' '+(el.options[i].value||'')).toLowerCase();if(hay.indexOf(t)>=0){{best=i;break;}}}}if(best<0)return JSON.stringify({{ok:false,error:'下拉框没有含「'+text+'」的选项（共 '+el.options.length+' 项）'}});var label=Array.from(el.options[best].text||'').slice(0,40).join('');var changed=el.selectedIndex!==best;var desc=Object.getOwnPropertyDescriptor(Object.getPrototypeOf(el),'value');if(desc&&desc.set){{desc.set.call(el,el.options[best].value);}}if(el.selectedIndex!==best){{el.selectedIndex=best;}}el.dispatchEvent(new Event('input',{{bubbles:true}}));el.dispatchEvent(new Event('change',{{bubbles:true}}));return JSON.stringify({{ok:true,selected:label,changed:changed}});}})({r},{})",
                    json!(text)
                );
                let reply = session
                    .call(
                        "Runtime.evaluate",
                        json!({ "expression": select_js, "returnByValue": true }),
                        Duration::from_secs(10),
                    )
                    .await
                    .map_err(|error| format!("下拉选中失败: {error}"))?;
                let value = evaluate_string(&reply)?;
                let parsed: Value = serde_json::from_str(&value).map_err(|e| format!("{e}"))?;
                if parsed.get("ok").and_then(Value::as_bool) == Some(true) {
                    let selected = parsed
                        .get("selected")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let changed = parsed
                        .get("changed")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    if changed {
                        return Ok(format!("已在 [ref {r}] 下拉框选中「{selected}」。"));
                    }
                    // changed=false：select 此前就停在目标项，本次没有任何值变化。
                    // 页面若有自绘标签/原生控件绘制的可见值，它可能是陈旧状态
                    // （真机淘宝登录页实测：select 停 +86、页面仍显 +1）。
                    return Ok(format!(
                        "已在 [ref {r}] 下拉框选中「{selected}」（下拉框此前就停在该项，值未变化）。\
                         注意：页面可见的选项标签可能仍是陈旧状态，向用户报告前请先用 \
                         browser_screenshot 目检可见文本核实。"
                    ));
                }
                return Err(parsed
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("下拉选中失败")
                    .to_string());
            }
        }
        // 触摸聚焦是行为拟真，不是功能必需——下方 JS `el.focus()` 才是真正的
        // 聚焦通路。仅 attached 态做合成 tap 聚焦（真实手势；离屏态注入点击
        // 在本机无效/超时，直接跳过），失败照常输入。
        let mut touch_note = String::new();
        let mobile = self.mobile_input.load(std::sync::atomic::Ordering::Relaxed);
        if mobile {
            if self.transport.overlay_attached().await
                && session
                    .call(
                        "Input.synthesizeTapGesture",
                        json!({ "x": x, "y": y }),
                        Duration::from_secs(10),
                    )
                    .await
                    .is_err()
            {
                touch_note = "（触摸聚焦失败，已用 JS focus 继续输入）".to_string();
            }
        } else {
            for kind in ["mousePressed", "mouseReleased"] {
                session
                    .call(
                        "Input.dispatchMouseEvent",
                        json!({
                            "type": kind, "x": x, "y": y,
                            "button": "left", "buttons": 1, "clickCount": 1,
                        }),
                        Duration::from_secs(10),
                    )
                    .await?;
            }
        }
        let clear = format!(
            "(function(ref){{var el=document.querySelector('[data-rclaw-ref=\"'+ref+'\"]');if(!el)return JSON.stringify({{ok:false,error:'引用不存在'}});el.focus();el.value='';el.dispatchEvent(new Event('input',{{bubbles:true}}));return JSON.stringify({{ok:true}});}})({r})"
        );
        let reply = session
            .call(
                "Runtime.evaluate",
                json!({ "expression": clear, "returnByValue": true }),
                Duration::from_secs(10),
            )
            .await?;
        check_eval_ok(&reply)?;
        let mut typed = 0usize;
        if self.mobile_input.load(std::sync::atomic::Ordering::Relaxed) {
            for ch in text.chars() {
                let unit = ch.to_string();
                // keyDown 带 text：Chromium 侧合成 char 事件（keypress/input）。
                let down = json!({
                    "type": "keyDown", "key": unit,
                    "text": unit, "unmodifiedText": unit,
                });
                match session
                    .call("Input.dispatchKeyEvent", down, Duration::from_secs(10))
                    .await
                {
                    Ok(_) => {}
                    Err(error) => {
                        // 内核拒收（老版本对非 ASCII text 有限制等）：整段回退
                        // insertText，保住输入能力。
                        tracing::debug!("逐字符键盘事件失败（回退 insertText）: {error}");
                        break;
                    }
                }
                session
                    .call(
                        "Input.dispatchKeyEvent",
                        json!({ "type": "keyUp", "key": unit }),
                        Duration::from_secs(10),
                    )
                    .await?;
                typed += 1;
                // 真人击键节奏（0.03-0.12s 随机间隔）。
                tokio::time::sleep(Duration::from_millis(jitter(30, 120) as u64)).await;
            }
        }
        if typed < text.chars().count() {
            // 逐字符通路失败（首字符即拒或中途拒）：只补未入场的剩余部分，
            // 已派发的字符不重复。
            let remaining: String = text.chars().skip(typed).collect();
            session
                .call(
                    "Input.insertText",
                    json!({ "text": remaining }),
                    Duration::from_secs(10),
                )
                .await?;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        Ok(format!(
            "已在 [ref {r}] 输入 {} 个字符。{touch_note}",
            text.chars().count()
        ))
    }

    /// 滑动页面。事件词汇随会话 UA 与挂载态分流（真机 vivo WebView83 实测）：
    /// 桌面走真实滚轮事件（`mouseWheel`，逐格带拟人抖动）；移动端 attached
    /// （面板展开、合成器活跃）走 `Input.synthesizeScrollGesture` 合成手势
    /// （唯一有效的注入滚动通路：0.2s ack + 真实滚动与惯性）；离屏（面板
    /// 收起、agent 自主驱动）合成器不活跃——touch/wheel/synthesize 全部
    /// ack 照常但位移为零，直接走页内程序化滚动（滚动事件照常派发，懒加载
    /// 正常触发）。鼠标滚轮在手机上既非人形输入、离屏又无效，不作为回退。
    pub async fn scroll(&self, notches: i32) -> Result<String, String> {
        let _op = self.op.lock().await;
        let session = self.session().await?;
        let (inner, visual) = self.viewports(&session).await?;
        // 事件坐标必须落在可见区域内；起点取视口中部最接近真人。
        let mobile = self.mobile_input.load(std::sync::atomic::Ordering::Relaxed);
        let (w, h) = if mobile { visual } else { inner };
        let (x, y) = (w / 2, h / 2);
        let mut note = String::new();
        let mut actual_px: i64 = 0;
        if mobile {
            let attached = self.transport.overlay_attached().await;
            let sign: i64 = if notches > 0 { 1 } else { -1 };
            let total_px = 120i64 * notches.unsigned_abs() as i64;
            let mut ambiguous = false;
            let mut attempted = false;
            let mut js_ran = false;
            // 最近一次登记链是否被 overscroll-contain 截断：被截断的链到界后禁止
            // sweep 换链——边界面板（弹层/抽屉）声明了「手势到此为止」，换链滚它
            // 背后的背景容器会绕过页面声明的滚动边界（codex r9）。
            let mut chain_bounded = false;
            if attached {
                // 逐段手势、逐段登记测量：600px 手势之间视口内容会移动（落点
                // 命中的容器可能变化），每段都对当前内容重新登记滚动链、实测
                // 该段位移——跨段复用首段登记会把新容器的位移记到旧链头上，
                // 造成漏记进度与重复补滚。登记与手势共用同一个抖动后的落点：
                // 中心贴着相邻容器边界时，差几个像素就是另一个滚动容器。
                while actual_px < total_px {
                    let chunk = (total_px - actual_px).min(600);
                    let gx = x + jitter(-6, 6);
                    let gy = y + jitter(-6, 6);
                    let (before, bounded) = self.scroll_target_begin(&session, gx, gy).await?;
                    chain_bounded = bounded;
                    // 登记即算「手势阶段已在此链上执行」：手势显式失败（事件
                    // 确定未送达）时补滚沿用这条链，而不是换落点重登记——抖动
                    // 落点可能命中 contain 边界面板，换中心点会绕过边界。
                    attempted = true;
                    if let Err(error) = self
                        .synth_scroll(&session, gx, gy, chunk, notches > 0)
                        .await
                    {
                        if error.contains("超时") {
                            ambiguous = true;
                            note = format!(
                                "（触摸手势超时，滚动可能仍在进行——未追加补滚；请用 browser_snapshot 核实位置: {error}）"
                            );
                        } else {
                            note = format!("（触摸手势滚动失败: {error}，缺口改用页内程序化滚动）");
                        }
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    let after = self.scroll_target_pos(&session).await?;
                    // 只设下限不设上限：scroll-snap 等会把终点调过头，实测超量
                    // 也是真实发生的位移，钳掉会少报并多滚缺口。
                    let gained = ((after - before) * sign).max(0);
                    if gained == 0 {
                        // 首段就零位移：手势被内核丢弃/被页面吞掉，直接转 JS。
                        if actual_px == 0 {
                            note = "（触摸手势未产生滚动，已改用页内程序化滚动）".to_string();
                        }
                        break;
                    }
                    actual_px += gained;
                }
            } else {
                note = "（面板收起：本机离屏态注入滚动无效果，已用页内程序化滚动——滚动事件正常触发懒加载）"
                    .to_string();
            }
            if !ambiguous && actual_px < total_px {
                if attempted && note.is_empty() {
                    note = "（触摸手势部分生效，缺口已用页内程序化滚动）".to_string();
                }
                // 补滚沿用登记链（手势阶段就在那条链上执行——含显式失败与
                // overscroll 截断链；换落点重新登记会命中旁边的背景容器，
                // 绕过手势被正确拦下的边界）。仅当手势阶段未执行（面板收起）
                // 时才按 (x,y) 新登记。
                if !attempted {
                    let (_, bounded) = self.scroll_target_begin(&session, x, y).await?;
                    chain_bounded = bounded;
                }
                let moved = self
                    .js_scroll(&session, sign * (total_px - actual_px))
                    .await?;
                js_ran = true;
                actual_px += moved;
                if actual_px < total_px {
                    // 主滚动链到界：全页扫一遍可视的内部滚动容器换链重试一轮——
                    // JD 移动详情页形态（2026-10-23 华为真机实测 0px 卡死）：主文档
                    // 已到底、详情主体（keyParametersFloor 等楼层）在自己的内部滚动
                    // 容器里，elementFromPoint 落点的祖先链登记不到它（落点在别处，
                    // 或容器内容尚未渲染暂无溢出入不了链）。链被 overscroll-contain
                    // 截断时禁止换链：边界面板声明了滚动边界，不得滚它背后的背景
                    // 容器（codex r9）。
                    if !chain_bounded {
                        match self
                            .adopt_inner_scroll_container(&session, notches > 0)
                            .await?
                        {
                            SweepOutcome::Adopted => {
                                let inner_moved = self
                                    .js_scroll(&session, sign * (total_px - actual_px))
                                    .await?;
                                if inner_moved > 0 {
                                    actual_px += inner_moved;
                                    note.push_str(
                                        "（主滚动链已到界，已切换内部可视滚动容器继续滚动）",
                                    );
                                }
                            }
                            SweepOutcome::Ambiguous => {
                                note.push_str("（检测到多个并列的可滚动容器，无法自动选择——请用 browser_snapshot 确认目标容器）");
                            }
                            SweepOutcome::None => {}
                        }
                    }
                }
                if actual_px < total_px {
                    note.push_str(&format!(
                        "（仍有 {}px 未能滚动：已到页面边界或滚动容器特殊）",
                        total_px - actual_px
                    ));
                }
            }
            if !ambiguous {
                let path = if !attempted || actual_px == 0 {
                    "页内程序化滚动"
                } else if js_ran {
                    "触摸手势+页内程序化滚动"
                } else {
                    "触摸手势"
                };
                note = format!("（通路：{path}；实际位移 {actual_px}px/请求 {total_px}px）{note}");
            }
        } else {
            for _ in 0..notches.unsigned_abs() {
                session
                    .call(
                        "Input.dispatchMouseEvent",
                        json!({
                            "type": "mouseWheel",
                            "x": x + jitter(-8, 8),
                            "y": y + jitter(-8, 8),
                            "deltaX": 0,
                            "deltaY": 120 * notches.signum(),
                        }),
                        Duration::from_secs(10),
                    )
                    .await?;
                tokio::time::sleep(Duration::from_millis(jitter(60, 160) as u64)).await;
            }
        }
        // 静置一拍让滚动/懒加载稳定，再回页面信息。
        tokio::time::sleep(Duration::from_millis(500)).await;
        let info = self.page_info(&session).await?;
        Ok(format!(
            "已{}滑动 {} 格。{note}\n{}",
            if notches > 0 { "向下" } else { "向上" },
            notches.unsigned_abs(),
            format_report(&info)
        ))
    }

    /// attached 态合成触摸滚动：整段位移切块为 ≤600px/段的手势，段间
    /// 80-200ms 抖动停顿、speed 抖动拟人。方向：`down` 为真 = 手指上移 =
    /// yDistance 负。`(x,y)` 必须与 [`Self::scroll_target_begin`] 的登记落点
    /// 完全一致（由调用方抖动一次后共用）——落点差几个像素可能命中相邻的
    /// 另一个滚动容器，登记 A 实际滚 B 会漏记进度。任一段失败即中止返回
    /// Err（已完成进度由调用方按实测位移校准，不在此累计）。
    async fn synth_scroll(
        &self,
        session: &Session,
        x: i64,
        y: i64,
        total_px: i64,
        down: bool,
    ) -> Result<(), String> {
        let mut remaining = total_px;
        while remaining > 0 {
            let step = remaining.min(600);
            let distance = if down { -step } else { step };
            session
                .call(
                    "Input.synthesizeScrollGesture",
                    json!({
                        "x": x,
                        "y": y,
                        "xDistance": 0,
                        "yDistance": distance,
                        "speed": jitter(1600, 2800),
                    }),
                    Duration::from_secs(15),
                )
                .await?;
            remaining -= step;
            if remaining > 0 {
                tokio::time::sleep(Duration::from_millis(jitter(80, 200) as u64)).await;
            }
        }
        Ok(())
    }

    /// 滚动链登记（每次 scroll 调用开始时执行一次）：从手势落点 (x,y) 向上收
    /// 集滚动容器链。入链条件：computed overflowY ∈ auto/scroll/overlay（是
    /// 滚动容器）且内容超高——overflow visible/hidden 不是滚动容器，不算边
    /// 界也不入链。命中 `overscroll-behavior-y: contain/none` 的滚动容器即截
    /// 断向上收集（根也不追加）——原生手势在此边界停住，进度测量与 JS 补滚
    /// 同样不得越过它滚背景；无溢出的滚动容器同样构成边界。遍历到根
    /// （scrollingElement）即止且根只以链尾身份出现一次。反向容器标志只认
    /// 真实 flex 布局的纵向反转（display 含 flex 且 flex-direction 含 column
    /// 与 reverse；row-reverse / 非 flex 元素的纵向 scrollTop 仍是常规
    /// [0,max]）。链节点与标志存 `window.__rclawSc`，后续读数与补滚全部引用
    /// 同一登记：前后两次 elementFromPoint 会因滚动把原容器移出落点，跨登记
    /// 读数会错账。返回 (链上 scrollTop 基线之和, 链是否被 contain 截断)——
    /// 截断标志供换链兜底判断：截断链到界禁止 sweep（codex r9）。
    /// 表达式必须返回字符串（[`evaluate_string`] 契约）。
    async fn scroll_target_begin(
        &self,
        session: &Session,
        x: i64,
        y: i64,
    ) -> Result<(i64, bool), String> {
        let js = format!(
            "(function(){{var se=document.scrollingElement||document.documentElement;\
             var chain=[],rev=[],el=document.elementFromPoint({x},{y}),bounded=false;\
             while(el&&el!==se){{\
             var cs=null;try{{cs=window.getComputedStyle(el);}}catch(e){{cs=null;}}\
             var oy=cs?cs.overflowY:'';\
             if(oy==='auto'||oy==='scroll'||oy==='overlay'){{\
             if(el.scrollHeight>el.clientHeight+1){{\
             var disp=cs?(cs.display||''):'';var fd=cs?(cs.flexDirection||''):'';\
             chain.push(el);rev.push(disp.indexOf('flex')>=0&&fd.indexOf('column')>=0&&fd.indexOf('reverse')>=0);}}\
             var ob=cs?(cs.overscrollBehaviorY||''):'';\
             if(ob==='contain'||ob==='none'){{bounded=true;break;}}}}\
             el=el.parentElement;}}\
             if(!bounded){{chain.push(se);rev.push(false);}}\
             window.__rclawSc={{c:chain,r:rev}};\
             var sum=0;for(var i=0;i<chain.length;i++)sum+=(chain[i].scrollTop|0);\
             return String(sum+'|'+(bounded?'1':'0'));}})()"
        );
        let reply = session
            .call(
                "Runtime.evaluate",
                json!({ "expression": js, "returnByValue": true }),
                Duration::from_secs(10),
            )
            .await?;
        let value = evaluate_string(&reply)?;
        let mut parts = value.split('|');
        let sum = parts
            .next()
            .and_then(|v| v.parse::<i64>().ok())
            .ok_or_else(|| format!("解析滚动进度失败: {value}"))?;
        let bounded = parts.next() == Some("1");
        Ok((sum, bounded))
    }

    /// 读登记滚动链（[`Self::scroll_target_begin`]）全部节点 scrollTop 之和。
    /// 单方向滚动下「和之差 = 各节点位移之和」= 内容实际移动距离（内层到边
    /// 链到外层的情形由根节点项覆盖）。
    async fn scroll_target_pos(&self, session: &Session) -> Result<i64, String> {
        let reply = session
            .call(
                "Runtime.evaluate",
                json!({
                    "expression":
                        "(function(){var s=window.__rclawSc;if(!s)return '0';\
                         var t=0;for(var i=0;i<s.c.length;i++)t+=(s.c[i].scrollTop|0);\
                         return String(t);})()",
                    "returnByValue": true
                }),
                Duration::from_secs(10),
            )
            .await?;
        evaluate_string(&reply)?
            .parse::<i64>()
            .map_err(|e| format!("解析滚动进度失败: {e}"))
    }

    /// 页内程序化滚动：对 [`Self::scroll_target_begin`] 登记的滚动链分步滚动
    /// （每步申请 ≤240px，30-90ms 节奏）。每步从链最内层起找第一个「当前方向
    /// 仍有剩余空间」的节点执行滚动并**回传实际位移**（容量可能小于申请步长：
    /// 容器钳位后余量自动落到链上更外层），Rust 按实际位移扣账，避免「扣了
    /// 整步、只滚了几像素」的距离丢失。容量按登记的反向标志（flex-direction
    /// 含 reverse，如 column-reverse 的 scrollTop ∈ [-max,0]）选择公式，常规
    /// 容器不受影响。根（scrollingElement）用 window.scrollBy，普通元素用
    /// `Element.scrollBy({behavior:'instant'})` 强制瞬时（容器声明
    /// scroll-behavior:smooth 时默认动画会被步进节奏打断而丢距离；老内核无
    /// Element.scrollBy 时回退 scrollTop 直写）。滚动事件照常派发（懒加载/
    /// IntersectionObserver 正常触发）；返回实际位移的绝对值。
    async fn js_scroll(&self, session: &Session, px: i64) -> Result<i64, String> {
        let dir = px.signum();
        let mut moved_total: i64 = 0;
        let mut remaining = px.abs();
        while remaining > 0 {
            let step = remaining.min(240);
            let js = format!(
                "(function(){{var s=window.__rclawSc;if(!s||!s.c)return 'NO';\
                 function sum(){{var t=0;for(var i=0;i<s.c.length;i++)t+=(s.c[i].scrollTop|0);return t;}}\
                 var b=sum();\
                 for(var i=0;i<s.c.length;i++){{var n=s.c[i];\
                 var max=n.scrollHeight-n.clientHeight,st=n.scrollTop,cap;\
                 if(s.r[i]){{cap=({dir}>0)?(-st):(st+max);}}\
                 else{{cap=({dir}>0)?(max-st):st;}}\
                 if(cap>1){{\
                 if(n===document.scrollingElement||n===document.documentElement){{\
                 window.scrollBy({{left:0,top:{},behavior:'instant'}});}}\
                 else if(typeof n.scrollBy==='function'){{\
                 n.scrollBy({{left:0,top:{},behavior:'instant'}});}}\
                 else{{n.scrollTop+={};}}\
                 return String(sum()-b);}}}}\
                 return 'END';}})()",
                dir * step,
                dir * step,
                dir * step
            );
            let reply = session
                .call(
                    "Runtime.evaluate",
                    json!({ "expression": js, "returnByValue": true }),
                    Duration::from_secs(10),
                )
                .await?;
            let value = evaluate_string(&reply)?;
            if value == "END" {
                break; // 整条链在当前方向都已到边：剩余距离滚不动，如实上报。
            }
            let moved = value.parse::<i64>().unwrap_or(0).abs();
            moved_total += moved;
            remaining -= moved;
            if moved == 0 {
                break; // 该步实际没滚到任何距离：继续只会空转，如实上报。
            }
            tokio::time::sleep(Duration::from_millis(jitter(30, 90) as u64)).await;
        }
        Ok(moved_total)
    }

    /// 主滚动链到界后的兜底：全页扫一遍「可视的最大内部滚动容器」完成换链登记
    /// （候选 = overflowY auto/scroll/overlay 且内容超高、请求方向有剩余容量；
    /// 按可见交叠面积取最大，column-reverse 容量口径同 js_scroll）。
    ///
    /// 可见性判据 = **命中测试采样**（codex 设计评审 Fix3 终版）：在候选的视口
    /// 交叠区取 5 点（中心 + 四象限），elementFromPoint 返回候选子树即计命中，
    /// ≥2 点命中才算可见。浏览器代为处理一切裁剪/变换/包含块逃逸——祖先裁剪
    /// 走查曾连续 5 轮被 codex 找出 CSS 边缘反例（r30-r34），已整体移除。残余
    /// 边界：被裁剪到采样点之外的候选会漏检 → 如实上报缺口，不虚报位移。
    /// **歧义裁决**：次大候选面积 ≥ 胜者 1/2 且互不嵌套时不自动选取。遍历用
    /// TreeWalker 惰性推进并在 4000 节点处提前终止。换链只影响本次调用。
    async fn adopt_inner_scroll_container(
        &self,
        session: &Session,
        down: bool,
    ) -> Result<SweepOutcome, String> {
        let js = r#"(function(){
            var se=document.scrollingElement||document.documentElement;
            var best=null,bestRev=false,bestScore=0,second=null,secondScore=0;
            var vh=window.innerHeight||600,vw=window.innerWidth||800;
            var dirSign=__DIR_SIGN__;
            var walker=document.createTreeWalker(document.documentElement||document.body,NodeFilter.SHOW_ELEMENT,null,false);
            var count=0,node;
            while((node=walker.nextNode())){
                if(++count>4000)break;
                var el=node;if(el===se)continue;
                var cs=null;try{cs=window.getComputedStyle(el);}catch(e){continue;}
                if(!cs)continue;
                if(cs.visibility==='hidden'||cs.visibility==='collapse')continue;
                if(parseFloat(cs.opacity||'1')===0)continue;
                // filter:opacity(0) 的 computed opacity 仍为 1（codex r41：候选
                // 自身同样检查，不只祖先）。
                var cfilt=cs.filter||'';
                if(cfilt.indexOf('opacity(0)')>=0||cfilt.indexOf('opacity(0%)')>=0)continue;
                // 透明祖先（codex r35/r39）：opacity 作用于整棵子树且不抑制
                // hit-test——逐祖先预扫描，任一 0 即整棵不可见；filter:opacity(0)
                // 的 computed opacity 仍为 1，一并检查（codex r39）。
                var o=el.parentElement;
                var transparent=false;
                while(o&&!transparent){
                    var ost=null;try{ost=window.getComputedStyle(o);}catch(e){ost=null;}
                    var ofilt=ost?(ost.filter||''):'';
                    if(ost
                        &&(parseFloat(ost.opacity||'1')===0
                            ||ofilt.indexOf('opacity(0)')>=0
                            ||ofilt.indexOf('opacity(0%)')>=0))
                    {
                        transparent=true;
                    }
                    o=o.parentElement;
                }
                if(transparent)continue;
                var oy=cs.overflowY;
                if(oy!=='auto'&&oy!=='scroll'&&oy!=='overlay')continue;
                if(el.scrollHeight<=el.clientHeight+1)continue;
                var rev=(cs.display||'').indexOf('flex')>=0&&(cs.flexDirection||'').indexOf('column')>=0&&(cs.flexDirection||'').indexOf('reverse')>=0;
                var rem;
                if(rev){rem=(dirSign>0)?(-el.scrollTop):(el.scrollHeight-el.clientHeight+el.scrollTop);}
                else{rem=(dirSign>0)?(el.scrollHeight-el.clientHeight-el.scrollTop):el.scrollTop;}
                if(rem<=1)continue;
                var box=el.getBoundingClientRect();
                if(box.width<40||box.height<40)continue;
                var vx1=Math.max(box.left,0),vy1=Math.max(box.top,0);
                var vx2=Math.min(box.right,vw),vy2=Math.min(box.bottom,vh);
                if(vx2-vx1<40||vy2-vy1<40)continue;
                // 命中测试采样（5 个互异点，≥4 命中才采纳）：elementFromPoint
                // 天然反映浏览器的裁剪/变换/包含块逃逸结果，无需自行解析——
                // 祖先裁剪走查在 r30-r34 连续产生 CSS 边缘反例后已整体移除，
                // 命中测试是浏览器代答的 ground truth。中心 + 四象限中点。
                // 已知残余（刻意保守）：fixed/absolute 后代与部分遮挡的命中
                // 语义不做精细区分——阈值调高后拿不准的候选一律不采纳，宁可
                // 如实上报缺口也不虚报位移。
                var hits=0;
                var pxs=[(vx1+vx2)/2,vx1+(vx2-vx1)*0.25,vx1+(vx2-vx1)*0.75,(vx1+vx2)/2,(vx1+vx2)/2];
                var pys=[(vy1+vy2)/2,(vy1+vy2)/2,(vy1+vy2)/2,vy1+(vy2-vy1)*0.25,vy1+(vy2-vy1)*0.75];
                for(var k=0;k<pxs.length;k++){
                    var t=document.elementFromPoint(pxs[k],pys[k]);
                    if(!(t&&(t===el||el.contains(t))))continue;
                    // fixed 后代不随祖先滚动（codex r35/r36/r42）：命中元素
                    // 自身（t!==el 时）或其与候选之间的 fixed 中间层使命中无效；
                    // absolute 中间层随面板滚动，不算逃逸（codex r37）。
                    var bad=false;
                    var a=t;
                    while(a&&a!==el){
                        var ast=null;try{ast=window.getComputedStyle(a);}catch(e){ast=null;}
                        if(ast&&ast.position==='fixed'){bad=true;break;}
                        a=a.parentElement;
                    }
                    if(!bad)hits++;
                }
                if(hits<4)continue;
                var ix=vx2-vx1,iy=vy2-vy1;
                var score=ix*iy;
                if(best===null){best=el;bestRev=rev;bestScore=score;continue;}
                var nested=best.contains(el)||el.contains(best);
                if(nested){
                    if(score>bestScore){best=el;bestRev=rev;bestScore=score;}
                    continue;
                }
                if(score>bestScore){second=best;secondScore=bestScore;best=el;bestRev=rev;bestScore=score;}
                else if(score>secondScore){second=el;secondScore=score;}
            }
            if(!best)return JSON.stringify({outcome:'none'});
            if(second&&secondScore*2>=bestScore&&!(best.contains(second)||second.contains(best)))
                return JSON.stringify({outcome:'ambiguous'});
            window.__rclawSc={c:[best],r:[bestRev]};
            return JSON.stringify({outcome:'adopted'});
        })()"#;
        let js = js.replace("__DIR_SIGN__", if down { "1" } else { "-1" });
        let reply = session
            .call(
                "Runtime.evaluate",
                json!({ "expression": js, "returnByValue": true }),
                Duration::from_secs(10),
            )
            .await?;
        let value = evaluate_string(&reply)?;
        let parsed: Value = serde_json::from_str(&value).map_err(|e| format!("{e}"))?;
        match parsed.get("outcome").and_then(Value::as_str) {
            Some("adopted") => Ok(SweepOutcome::Adopted),
            Some("ambiguous") => Ok(SweepOutcome::Ambiguous),
            _ => Ok(SweepOutcome::None),
        }
    }

    /// 事件坐标基准视口（双口径）：桌面滚轮用窗口 innerWidth/innerHeight
    /// （滚轮坐标必须落在窗口视口内，screen 是整个显示器）；移动触摸用可视
    /// 视口——页面被缩小适配时（无 viewport meta 的桌面页，Chrome 手机版按
    /// 980 布局回退再缩小）innerWidth 是布局宽度而非可视宽度，可视宽度恒等
    /// 于 screen.width，可视高度 = visualViewport.height × scale（未缩放时
    /// ≈ innerHeight）。
    async fn viewports(&self, session: &Session) -> Result<((i64, i64), (i64, i64)), String> {
        let reply = session
            .call(
                "Runtime.evaluate",
                json!({
                    "expression":
                        "JSON.stringify({iw:window.innerWidth||800,ih:window.innerHeight||600,sw:(screen&&screen.width)||0,vh:(function(){var vv=window.visualViewport;return vv?Math.round(vv.height*(vv.scale||1)):0;})()})",
                    "returnByValue": true
                }),
                Duration::from_secs(10),
            )
            .await?;
        let value = evaluate_string(&reply)?;
        let parsed: Value =
            serde_json::from_str(&value).map_err(|e| format!("解析视口尺寸失败: {e}"))?;
        let inner = (
            parsed.get("iw").and_then(Value::as_i64).unwrap_or(800),
            parsed.get("ih").and_then(Value::as_i64).unwrap_or(600),
        );
        let screen_w = parsed.get("sw").and_then(Value::as_i64).unwrap_or(0);
        let visual_h = parsed.get("vh").and_then(Value::as_i64).unwrap_or(0);
        let visual = (
            if screen_w > 0 { screen_w } else { inner.0 },
            if visual_h > 0 { visual_h } else { inner.1 },
        );
        Ok((inner, visual))
    }

    /// 截图到工作区 browser/ 下（内核相关实现见
    /// [`DevtoolsTransport::capture_screenshot`]），返回人读结果。
    pub async fn screenshot(&self) -> Result<String, String> {
        let _op = self.op.lock().await;
        let session = self.session().await?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let name = format!("screenshot_{stamp}.png");
        let dest = self.transport.screenshot_dir().join(&name);
        // 全新工作区还没有 browser/ 目录，先建（幂等）。
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("创建截图目录失败: {e}"))?;
        }
        self.transport.capture_screenshot(&session, &dest).await
    }

    /// 单纯导航并等待加载完成。
    pub async fn navigate_simple(&self, url: &str) -> Result<(), String> {
        let _op = self.op.lock().await;
        self.navigate_wait(url, None, Duration::from_secs(40))
            .await
            .map(|_| ())
    }

    /// 在同一 CDP 会话中先安装观察脚本，再开始导航。
    /// 登录页交互可能早于所有子资源加载完成；只等 Chromium 接受导航。
    pub async fn navigate_login_page(&self, url: &str, source: &str) -> Result<(), String> {
        let _op = self.op.lock().await;
        let session = self.session().await?;
        session
            .call(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": source }),
                Duration::from_secs(10),
            )
            .await?;
        let result = session
            .call(
                "Page.navigate",
                json!({ "url": url }),
                Duration::from_secs(20),
            )
            .await?;
        if result
            .get("errorText")
            .and_then(Value::as_str)
            .is_some_and(|error| !error.is_empty())
        {
            return Err("浏览器未能打开厂商登录页".to_string());
        }
        Ok(())
    }

    /// 当前页面 URL（登录提取前校验 origin 用）。
    pub async fn current_url(&self) -> Result<String, String> {
        self.evaluate_json("location.href")
            .await
            .map(|url| url.trim().to_string())
    }

    /// 在当前页面执行任意 JS 表达式（`returnByValue`），返回字符串结果。
    pub async fn evaluate_json(&self, expression: &str) -> Result<String, String> {
        let _op = self.op.lock().await;
        let session = self.session().await?;
        let reply = session
            .call(
                "Runtime.evaluate",
                json!({ "expression": expression, "returnByValue": true, "awaitPromise": true }),
                Duration::from_secs(15),
            )
            .await?;
        evaluate_string(&reply)
    }

    /// 读取**指定 URL** 适用的 cookie（`Network.getCookies`，含 httpOnly）。
    ///
    /// 与 `all_cookies` 的区别：只返回这些 URL 会实际携带的 cookie（浏览器按
    /// domain/path/secure 逐条判定），避免把同域其它路径的 cookie 也带进登录材料
    /// （A07）。
    pub async fn cookies_for_urls(&self, urls: &[&str]) -> Result<Vec<CookieRecord>, String> {
        let _op = self.op.lock().await;
        let session = self.session().await?;
        let reply = session
            .call(
                "Network.getCookies",
                json!({ "urls": urls }),
                Duration::from_secs(15),
            )
            .await?;
        let cookies = reply
            .get("cookies")
            .and_then(Value::as_array)
            .ok_or_else(|| "读取 cookie 失败".to_string())?;
        Ok(cookies
            .iter()
            .map(|cookie| CookieRecord {
                name: cookie
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                value: cookie
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                domain: cookie
                    .get("domain")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                path: cookie
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                http_only: cookie
                    .get("httpOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                secure: cookie
                    .get("secure")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                expires: cookie.get("expires").and_then(Value::as_f64).unwrap_or(0.0),
            })
            .collect())
    }

    /// 读取浏览器实例的全部 cookie（含 httpOnly；登录提取必需）。
    pub async fn all_cookies(&self) -> Result<Vec<CookieRecord>, String> {
        let _op = self.op.lock().await;
        let session = self.session().await?;
        let reply = session
            .call("Network.getAllCookies", json!({}), Duration::from_secs(15))
            .await?;
        let cookies = reply
            .get("cookies")
            .and_then(Value::as_array)
            .ok_or_else(|| "读取 cookie 失败".to_string())?;
        Ok(cookies
            .iter()
            .map(|cookie| CookieRecord {
                name: cookie
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                value: cookie
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                domain: cookie
                    .get("domain")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                path: cookie
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("/")
                    .to_string(),
                http_only: cookie
                    .get("httpOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                secure: cookie
                    .get("secure")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                expires: cookie
                    .get("expires")
                    .and_then(Value::as_f64)
                    .unwrap_or(-1.0),
            })
            .collect())
    }

    /// 销毁会话（下次任何 browser 工具使用时自动重建）。
    pub async fn close(&self) -> Result<String, String> {
        let _op = self.op.lock().await;
        {
            let mut guard = self.session.lock().await;
            *guard = None;
        }
        self.transport.shutdown().await?;
        Ok("浏览器会话已关闭（资源已释放，下次使用自动重建）。".to_string())
    }

    /// 定位 ref 元素中心（type_text 等坐标通路用）：零尺寸元素返回硬错误——
    /// 输入无法通过坐标命中；点按的零尺寸降级在 [`Self::click`] 内单次 evaluate
    /// 完成（codex 设计评审 Fix1）。
    async fn element_center(&self, session: &Session, r: u32) -> Result<(i64, i64), String> {
        let js = format!(
            "(function(ref){{var el=document.querySelector('[data-rclaw-ref=\"'+ref+'\"]');if(!el)return JSON.stringify({{ok:false,error:'引用 #'+ref+' 不存在（页面可能已跳转，请重新 browser_snapshot）'}});el.scrollIntoView({{block:'center'}});var box=el.getBoundingClientRect();if(box.width===0&&box.height===0)return JSON.stringify({{ok:false,error:'元素无尺寸（不可见）'}});return JSON.stringify({{ok:true,x:Math.round(box.left+box.width/2),y:Math.round(box.top+box.height/2)}});}})({r})"
        );
        let reply = session
            .call(
                "Runtime.evaluate",
                json!({ "expression": js, "returnByValue": true }),
                Duration::from_secs(10),
            )
            .await?;
        let value = evaluate_string(&reply)?;
        let parsed: Value = serde_json::from_str(&value).map_err(|e| format!("{e}"))?;
        if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(parsed
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("定位元素失败")
                .to_string());
        }
        Ok((
            parsed.get("x").and_then(Value::as_i64).unwrap_or(0),
            parsed.get("y").and_then(Value::as_i64).unwrap_or(0),
        ))
    }

    /// 页内 JS 点击：不依赖坐标与手势管线，按 ref 直接对元素触发 click 事件。
    /// 离屏态（面板收起）与不可见元素（无坐标可注入）的可靠通路。
    async fn js_click(&self, session: &Session, r: u32) -> Result<(), String> {
        let js = format!(
            "(function(){{var el=document.querySelector('[data-rclaw-ref=\"{r}\"]');\
             if(!el)return 'MISSING';\
             if(typeof el.click==='function'){{el.click();}}\
             else{{el.dispatchEvent(new MouseEvent('click',{{bubbles:true,cancelable:true}}));}}\
             return 'OK';}})()"
        );
        let reply = session
            .call(
                "Runtime.evaluate",
                json!({ "expression": js, "returnByValue": true }),
                Duration::from_secs(10),
            )
            .await?;
        if evaluate_string(&reply)? != "OK" {
            return Err("元素不存在（页面可能已跳转，请重新 browser_snapshot）".to_string());
        }
        Ok(())
    }

    async fn page_info(&self, session: &Session) -> Result<PageInfo, String> {
        let reply = session
            .call(
                "Runtime.evaluate",
                json!({ "expression": PAGE_INFO_JS, "returnByValue": true }),
                Duration::from_secs(15),
            )
            .await?;
        let value = evaluate_string(&reply)?;
        serde_json::from_str(&value).map_err(|e| format!("解析页面信息失败: {e}"))
    }
}

/// Runtime.evaluate 的应答里取字符串值（有异常则报错）。
fn evaluate_string(reply: &Value) -> Result<String, String> {
    if let Some(exception) = reply.get("exceptionDetails") {
        let text = exception
            .get("exception")
            .and_then(|e| e.get("description"))
            .and_then(Value::as_str)
            .or_else(|| exception.get("text").and_then(Value::as_str))
            .unwrap_or("未知脚本异常");
        return Err(format!("页面脚本异常: {text}"));
    }
    reply
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "页面脚本无返回".to_string())
}

/// `{ok:true}` 形态的脚本应答校验。
fn check_eval_ok(reply: &Value) -> Result<(), String> {
    let value = evaluate_string(reply)?;
    let parsed: Value = serde_json::from_str(&value).map_err(|e| format!("{e}"))?;
    if parsed.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    Err(parsed
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("脚本执行失败")
        .to_string())
}

// ---------------------------------------------------------------------------
// 拟人化：UA 清洗、webdriver 掩蔽、交互抖动
// ---------------------------------------------------------------------------

/// `navigator.webdriver` 掩蔽脚本：挂在 `Navigator.prototype` 上，经
/// `Page.addScriptToEvaluateOnNewDocument` 对之后每次新文档生效。自动化
/// 最经典的 JS 指纹，反爬站点第一查它。
const WEBDRIVER_MASK_JS: &str =
    "Object.defineProperty(Navigator.prototype, 'webdriver', { get: () => undefined });";

/// stealth 注入（真机 bot.sannysoft.com + Runtime.evaluate 探针实测的暴露项，
/// 每项对应基线证据；新文档生效）：
/// - `document.hasFocus()`：离屏 WebView / 无焦点悬浮窗实测 false，前台浏览器
///   恒 true——CDP 焦点模拟（Emulation.setFocusEmulationEnabled）是主修，此
///   覆写兜底内核不支持模拟时的老版本 WebView；
/// - `window.chrome`：Chrome Mobile 有、WebView 无（最经典的 WebView 判据，
///   sannysoft「Chrome (New)」红），注入只读最小 shim（app/runtime/csi/loadTimes）；
/// - `navigator.plugins/mimeTypes`：WebView 空数组（sannysoft 两项红），补齐
///   Chrome Mobile 标准 PDF Viewer 三件套（PluginArray/MimeTypeArray 原型链
///   保真，instanceof 检测过）。
///
/// 明确不做（实测无需或有意放弃，防后人补）：
/// - WebGL UNMASKED_RENDERER hook——真机实测已是真 GPU（Adreno 616，离屏 +
///   软件层不影响 WebGL 的 GL 上下文，sannysoft 该项绿）；
/// - canvas 噪声注入——破坏正常页面渲染；
/// - 字体/AudioContext 指纹——性价比低；
/// - Runtime.enable 深层检测对抗——无干净解法。
const STEALTH_JS: &str = r#"(function(){
  try { Object.defineProperty(document, 'hasFocus', { value: function(){ return true; }, configurable: true }); } catch (e) {}
  try {
    if (typeof window.chrome === 'undefined') {
      var noop = function(){};
      var chrome = {
        app: { isInstalled: false,
               InstallState: { DISABLED: 'disabled', INSTALLED: 'installed', NOT_INSTALLED: 'not_installed' },
               RunningState: { CANNOT_RUN: 'cannot_run', READY_TO_RUN: 'ready_to_run', RUNNING: 'running' },
               getDetails: function(){ return null; }, getIsInstalled: function(){ return false; },
               installState: function(){ return 'disabled'; } },
        runtime: { PlatformOs: { MAC: 'mac', WIN: 'win', ANDROID: 'android', CROS: 'cros', LINUX: 'linux', OPENBSD: 'openbsd' },
                   PlatformArch: { ARM: 'arm', ARM64: 'arm64', MIPS: 'mips', MIPS64: 'mips64', X86_32: 'x86-32', X86_64: 'x86-64' },
                   PlatformNaclArch: { ARM: 'arm', MIPS: 'mips', MIPS64: 'mips64', X86_32: 'x86-32', X86_64: 'x86-64' },
                   OnInstalledReason: { CHROME_UPDATE: 'chrome_update', INSTALL: 'install', SHARED_MODULE_UPDATE: 'shared_module_update', UPDATE: 'update' },
                   OnRestartReason: { APP_UPDATE: 'app_update', OS_UPDATE: 'os_update', SESSION_UPDATE: 'session_update' },
                   RequestUpdateCheckStatus: { NO_UPDATE: 'no_update', THROTTLED: 'throttled', UPDATE_AVAILABLE: 'update_available' },
                   connect: noop, sendMessage: noop },
        csi: function(){ return { startE: Date.now(), onloadT: Date.now(), pageT: 0, tran: 0 }; },
        loadTimes: function(){ return { requestTime: Date.now() / 1000, startLoadTime: Date.now() / 1000, commitLoadTime: Date.now() / 1000, finishDocumentLoadTime: Date.now() / 1000, finishLoadTime: Date.now() / 1000, firstPaintTime: Date.now() / 1000, firstPaintAfterLoadTime: 0, navigationType: 'Other', wasFetchedViaSpdy: false, wasNpnNegotiated: true, npnNegotiatedProtocol: 'h2', wasAlternateProtocolAvailable: false, connectionInfo: 'h2' }; }
      };
      Object.defineProperty(window, 'chrome', { value: chrome, writable: false, configurable: false });
    }
  } catch (e) {}
  try {
    if (navigator.plugins && navigator.plugins.length === 0) {
      var makeMime = function(type){
        var m = Object.create(window.MimeType ? MimeType.prototype : Object.prototype);
        Object.defineProperties(m, {
          type: { value: type }, suffixes: { value: 'pdf' },
          description: { value: 'Portable Document Format' }
        });
        return m;
      };
      var pdf = makeMime('application/pdf');
      var textPdf = makeMime('text/pdf');
      var makePlugin = function(name){
        var p = Object.create(window.Plugin ? Plugin.prototype : Object.prototype);
        Object.defineProperties(p, {
          name: { value: name }, filename: { value: 'internal-pdf-viewer' },
          description: { value: 'Portable Document Format' }, length: { value: 2 },
          0: { value: pdf }, 1: { value: textPdf }
        });
        return p;
      };
      var list = ['PDF Viewer', 'Chrome PDF Viewer', 'Chromium PDF Viewer'].map(makePlugin);
      // MimeType.enabledPlugin 反向引用：不给自有值的话，页面读它会命中原生
      // getter 并因接收者无内部槽抛 TypeError（PDF 探测页常见路径）。
      try {
        Object.defineProperty(pdf, 'enabledPlugin', { value: list[0] });
        Object.defineProperty(textPdf, 'enabledPlugin', { value: list[0] });
      } catch (e) {}
      var plugins = Object.create(window.PluginArray ? PluginArray.prototype : Object.prototype);
      Object.defineProperty(plugins, 'length', { value: list.length });
      for (var i = 0; i < list.length; i++) {
        (function(idx){
          Object.defineProperty(plugins, idx, { value: list[idx], enumerable: true });
          Object.defineProperty(plugins, list[idx].name, { value: list[idx] });
        })(i);
      }
      Object.defineProperty(plugins, 'item', { value: function(i){ return list[i] || null; } });
      Object.defineProperty(plugins, 'namedItem', { value: function(n){
        for (var j = 0; j < list.length; j++) { if (list[j].name === n) return list[j]; }
        return null;
      } });
      Object.defineProperty(navigator, 'plugins', { value: plugins, configurable: true });
      var mimes = Object.create(window.MimeTypeArray ? MimeTypeArray.prototype : Object.prototype);
      var mList = [pdf, textPdf];
      Object.defineProperty(mimes, 'length', { value: mList.length });
      for (var k = 0; k < mList.length; k++) {
        (function(idx){ Object.defineProperty(mimes, idx, { value: mList[idx], enumerable: true }); })(k);
      }
      Object.defineProperty(mimes, 'item', { value: function(i){ return mList[i] || null; } });
      Object.defineProperty(mimes, 'namedItem', { value: function(n){
        for (var l = 0; l < mList.length; l++) { if (mList[l].type === n) return mList[l]; }
        return null;
      } });
      Object.defineProperty(navigator, 'mimeTypes', { value: mimes, configurable: true });
    }
  } catch (e) {}
})()"#;

/// 会话建立后的拟人化注入（各步骤失败仅记日志不阻断——内核/版本能力有差异）：
/// UA 清洗覆写（带一致性的 Client Hints 元数据）+ 焦点模拟 + webdriver 掩蔽 +
/// stealth 注入。返回移动端判定（Android UA → touch/键盘事件词汇），与 UA
/// 覆写同源（同一份 UA 判定词汇才自洽）。
async fn humanize_session(session: &Session) -> bool {
    let ua = match session
        .call(
            "Runtime.evaluate",
            json!({ "expression": "navigator.userAgent", "returnByValue": true }),
            Duration::from_secs(10),
        )
        .await
    {
        Ok(reply) => evaluate_string(&reply).unwrap_or_default(),
        Err(error) => {
            tracing::warn!("CDP 拟人化：读取 UA 失败（跳过 UA 覆写）: {error}");
            return false;
        }
    };
    if ua.trim().is_empty() {
        tracing::warn!("CDP 拟人化：UA 为空（跳过 UA 覆写）");
        return false;
    }
    let mobile = ua_is_mobile(&ua);
    let cleaned = humanize_ua(&ua);
    let mut params = json!({ "userAgent": cleaned });
    // Client Hints 元数据优先沿用内核真实值（UA 只摘了 Headless/wv 标记，版本/
    // 平台本就与内核一致，真实值最不容易露馅）；拿不到或键不合 CDP 契约时退回
    // 从 UA 字符串合成的保守值。
    let metadata = match read_ua_metadata(session).await {
        Some(metadata) if valid_ua_metadata(&metadata) => Some(metadata),
        _ => user_agent_metadata(&cleaned),
    };
    if let Some(metadata) = metadata {
        params["userAgentMetadata"] = metadata;
    }
    match session
        .call(
            "Network.setUserAgentOverride",
            params,
            Duration::from_secs(10),
        )
        .await
    {
        Ok(_) => tracing::info!(ua = %cleaned, "CDP 拟人化：UA 已覆写"),
        Err(error) => {
            // 元数据不合 CDP 契约会被整个拒绝：退回仅覆写 UA 字符串，保住
            // 去 Headless/wv 标记的主要收益。
            tracing::warn!("CDP 拟人化：带元数据覆写失败（{error}），退回仅 UA 字符串覆写");
            match session
                .call(
                    "Network.setUserAgentOverride",
                    json!({ "userAgent": cleaned }),
                    Duration::from_secs(10),
                )
                .await
            {
                Ok(_) => {
                    tracing::info!(ua = %cleaned, "CDP 拟人化：UA 已覆写（无 Client Hints 元数据）")
                }
                Err(error) => tracing::warn!("CDP 拟人化：UA 覆写失败: {error}"),
            }
        }
    }
    if let Err(error) = session
        .call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": WEBDRIVER_MASK_JS }),
            Duration::from_secs(10),
        )
        .await
    {
        tracing::warn!("CDP 拟人化：webdriver 掩蔽注入失败: {error}");
    }
    // 焦点模拟：离屏 WebView / 无焦点悬浮窗的 document.hasFocus() 实测 false，
    // 前台浏览器恒 true。CDP 焦点模拟开启后内核还会派发真实 focus 事件。
    if let Err(error) = session
        .call(
            "Emulation.setFocusEmulationEnabled",
            json!({ "enabled": true }),
            Duration::from_secs(10),
        )
        .await
    {
        tracing::warn!("CDP 拟人化：焦点模拟开启失败（hasFocus 覆写兜底）: {error}");
    }
    if let Err(error) = session
        .call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": STEALTH_JS }),
            Duration::from_secs(10),
        )
        .await
    {
        tracing::warn!("CDP 拟人化：stealth 注入失败: {error}");
    }
    mobile
}

/// UA 拟人化清洗：桌面无头实例自报 `HeadlessChrome/…`、安卓 WebView 自报
/// `; wv`——都是反爬体系的头号特征，清洗成同内核的普通浏览器身份。
fn humanize_ua(ua: &str) -> String {
    let cleaned = ua.replace("HeadlessChrome/", "Chrome/");
    if cleaned.contains("Android") {
        cleaned.replace("; wv", "")
    } else {
        cleaned
    }
}

/// 交互事件词汇判定：Android UA（手机/平板）→ touch 拖拽 + 逐字符键盘
/// （真机没有滚轮，也不发鼠标事件——事件词汇与 UA 矛盾是行为检测证据）；
/// 其余（桌面无头实例）→ 鼠标/滚轮/IME 通路。
fn ua_is_mobile(ua: &str) -> bool {
    ua.contains("Android")
}

/// 读取内核真实的 Client Hints 元数据：getHighEntropyValues 只回高熵部分，
/// brands/mobile 在低熵的 `navigator.userAgentData` 上，合在一起才是 CDP
/// setUserAgentOverride 需要的完整形态。
async fn read_ua_metadata(session: &Session) -> Option<Value> {
    let js = "(async()=>{try{if(!navigator.userAgentData)return '';const d=await navigator.userAgentData.getHighEntropyValues(['architecture','model','platform','platformVersion','uaFullVersion','fullVersionList']);return JSON.stringify({brands:navigator.userAgentData.brands,mobile:navigator.userAgentData.mobile,...d})}catch(e){return ''}})()";
    let reply = session
        .call(
            "Runtime.evaluate",
            json!({ "expression": js, "returnByValue": true, "awaitPromise": true }),
            Duration::from_secs(10),
        )
        .await
        .ok()?;
    let value = evaluate_string(&reply).ok()?;
    if value.trim().is_empty() {
        return None;
    }
    serde_json::from_str(&value).ok()
}

/// CDP `userAgentMetadata` 的必填键：缺任何一个整个覆写调用都会被拒。
/// 页面可用 Permissions-Policy 削减高熵字段，真实值必须过这道校验才可用。
fn valid_ua_metadata(metadata: &Value) -> bool {
    const REQUIRED: [&str; 7] = [
        "brands",
        "platform",
        "platformVersion",
        "architecture",
        "model",
        "mobile",
        "fullVersionList",
    ];
    let Some(map) = metadata.as_object() else {
        return false;
    };
    REQUIRED.iter().all(|key| map.contains_key(*key))
        && map
            .get("brands")
            .and_then(Value::as_array)
            .is_some_and(|brands| !brands.is_empty())
}

/// 从清洗后的 UA 合成 Client Hints 元数据（内核真实值拿不到时的兜底）：
/// `Sec-CH-UA` 系列请求头由它生成，只改 UA 字符串不动 Client Hints，两边
/// 对不上等于自报覆写。只陈述 UA 里可考证的事实——平台/OS 版本/架构/机型
/// 全部取自 UA 本身，拿不准的字段宁缺毋滥，不编造高熵指纹。
fn user_agent_metadata(ua: &str) -> Option<Value> {
    let rest = ua.split("Chrome/").nth(1)?;
    let full = rest.split(' ').next()?;
    let major = full.split('.').next()?;
    if major.is_empty() {
        return None;
    }
    // Edge 的 UA 额外带 Edg/<full>：品牌与完整版本必须跟 Edge 走，否则
    // UA 自报 Edge、Sec-CH-UA 却说 Chrome。
    let edge_full = ua
        .split("Edg/")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .filter(|version| !version.is_empty());
    let brand_name = if edge_full.is_some() {
        "Microsoft Edge"
    } else {
        "Google Chrome"
    };
    let brand_full = edge_full.unwrap_or(full);
    // 平台与 OS 版本考证自 UA 本身（浏览器就跑在本机，UA 即事实）；
    // macOS 的 UA 冻结在 10_15_7，照实换算不编造真实系统版本；Linux 无
    // 版本信息，platformVersion 留空。
    let android = ua.contains("Android");
    let (platform, platform_version) = if android {
        // "…; Android 13; …" → "13.0.0"；已有小数段的（如 "8.1.0"）照原样保留，
        // 不能拼成 "8.1.0.0.0"。
        let version = ua
            .split("Android ")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .map(str::trim)
            .unwrap_or_default();
        let platform_version = if version.is_empty() {
            String::new()
        } else if version.contains('.') {
            version.to_string()
        } else {
            format!("{version}.0.0")
        };
        ("Android", platform_version)
    } else if ua.contains("Windows NT") {
        // "Windows NT 10.0"（Win10/11 同版号）→ "10.0.0"。
        let version = ua
            .split("Windows NT ")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .map(str::trim)
            .unwrap_or("10.0");
        ("Windows", format!("{version}.0"))
    } else if ua.contains("Mac OS X") {
        let version = ua
            .split("Mac OS X ")
            .nth(1)
            .and_then(|rest| rest.split(')').next())
            .unwrap_or("10_15_7")
            .replace('_', ".");
        ("macOS", version)
    } else if ua.contains("Linux") {
        ("Linux", String::new())
    } else {
        return None;
    };
    // 架构只在 UA 明说时才填（安卓 UA 一般不写，留空不编造——x86 模拟器
    // 配 "arm" 是自曝）；桌面 UA 的 64 位标记映射 x86。
    let architecture = if ua.contains("x86_64") || ua.contains("Win64") || ua.contains("WOW64") {
        "x86"
    } else if ua.contains("aarch64") || ua.contains("arm") {
        "arm"
    } else if ua.contains("x86") {
        "x86"
    } else {
        ""
    };
    // 手机 / 平板按 Chrome 的 UA 规则：Mobile 令牌区分（平板 UA 无 Mobile）。
    let mobile = android && ua.contains("Mobile");
    // 安卓 UA 括号段带机型（如 "…; Android 13; Pixel 7"），model 字段与之一致；
    // 真实 WebView 常带 Build 指纹（"Pixel 7 Build/TQ3A…"），只留机型名。
    let model = if android {
        ua.split('(')
            .nth(1)
            .and_then(|inner| inner.split(')').next())
            .and_then(|seg| seg.split(';').nth(2))
            // 先剥 Build 指纹再 trim：无机型的预览版 UA（"...; Build/BP22…"）
            // 截完是空串，不能把 "Build/…" 当机型写进 Client Hints。
            .and_then(|model| model.split(" Build/").next())
            .unwrap_or_default()
            .trim()
            .to_string()
    } else {
        String::new()
    };
    Some(json!({
        "brands": [
            { "brand": "Not A;Brand", "version": "99" },
            { "brand": "Chromium", "version": major },
            { "brand": brand_name, "version": brand_full.split('.').next().unwrap_or(major) },
        ],
        "fullVersion": brand_full,
        "fullVersionList": [
            { "brand": "Not A;Brand", "version": "99.0.0.0" },
            { "brand": "Chromium", "version": full },
            { "brand": brand_name, "version": brand_full },
        ],
        "platform": platform,
        "platformVersion": platform_version,
        "architecture": architecture,
        "model": model,
        "mobile": mobile,
    }))
}

/// 区间内随机整数（交互拟人抖动用；时钟纳秒作熵源，失败取下界）。
fn jitter(lo: i64, hi: i64) -> i64 {
    let span = (hi - lo + 1).max(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as i64)
        .unwrap_or(0);
    lo + nanos % span
}

#[derive(serde::Deserialize)]
struct PageInfo {
    url: String,
    title: String,
    #[serde(default)]
    blocked: String,
}

fn format_report(info: &PageInfo) -> String {
    let mut out = format!(
        "已打开：{}\n标题：{}",
        clip_label(&info.url, PAGE_URL_MAX_CHARS),
        clip_label(&info.title, PAGE_TITLE_MAX_CHARS)
    );
    if !info.blocked.is_empty() {
        push_blocked_note(&mut out, &info.blocked);
    }
    out
}

/// 风控/同意页标注的人读说明（browser_navigate 与 click 后的页面报告共用）。
fn push_blocked_note(out: &mut String, reason: &str) {
    out.push_str(&format!(
        "\n\n⚠️ 检测到{reason}——这是 Google 的风控/同意页，非程序故障。风控页（CAPTCHA）\
         与出口 IP 信誉相关，立刻重试通常加重；同意页可 browser_snapshot 后点按勾选框继续。"
    ));
}

// ---------------------------------------------------------------------------
// 页面脚本常量
// ---------------------------------------------------------------------------

/// 页面信息（URL / 标题 / 风控与同意页检测）。
const PAGE_INFO_JS: &str = "(function(){var href=location.href||'';var text=(document.body&&document.body.innerText)||'';var blocked='';if(/google\\.[a-z.]+\\/sorry/i.test(href)||/unusual traffic/i.test(text))blocked='Google CAPTCHA 风控页（/sorry/）';else if(/^consent\\./.test(location.hostname)||/before you continue/i.test(text))blocked='同意页（consent）';return JSON.stringify({url:href,title:document.title||'',blocked:blocked});})()";

/// 紧凑可交互元素清单：给每个可交互/标题元素盖 data-rclaw-ref 章，输出
/// `[ref] 角色: 文本 → 链接` 扁平列表（模型按 ref 定位操作）。
///
/// 可见性标注（与点击的口径一致，2026-10-23 华为真机京东详情页实踩）：宽高均为
/// 0 的折叠/未渲染元素照常收录但标〔零尺寸〕——不过滤（按引用的页内点击仍可
/// 触发其处理器，如懒加载楼层的 tab），只让 agent 在快照阶段就知道该 ref 坐标
/// 点击无效；此前快照与 click 各说各话，agent 拿着必败的 ref 去点、失败还成了
/// 卡死完成闸门的 effectful 错误。
///
/// 盲区提示触发阈值：含 ≥30 字文本的非交互元素达到该数量才提示。表单页/
/// 空白加载页不触发；2026-10-21 华为真机京东结果页 12 张商品卡实测命中。
const SNAPSHOT_HINT_MIN_NON_INTERACTIVE: u64 = 5;

/// 快照盲区提示：快照只收录可交互元素，「快照看不见」与「页面没有」在返回
/// 值里无法区分——2026-10-21 京东真机实踩：手机结果页商品卡是无 href 的
/// div，模型拿快照 0 商品链接当「商品接口软返空」证据收尾，页面实有 12 张
/// 可提取卡片。在快照尾部如实标注这批内容的存在与出路，让误判在工具返回
/// 值内部就被反驳，而不是依赖技能文本里的远处规则。
fn append_snapshot_hint(text: String, non_interactive: Option<u64>) -> String {
    let Some(n) = non_interactive else {
        return text;
    };
    if n < SNAPSHOT_HINT_MIN_NON_INTERACTIVE {
        return text;
    }
    format!(
        "{text}\n\n提示：本页另有 {n} 处含文本的非交互内容（图文卡片/数据行/文章段落等），\
         本快照只收录可交互元素、看不到它们——判定「页面是否为空、有没有目标内容」\
         请用 browser_extract 按 CSS 选择器提取，不要以本快照为准。"
    )
}

/// 快照盲区普查（SNAPSHOT_JS 尾部的 non_interactive 计数）三条不变量：
/// ① 排除表与快照收录选择器对齐（含 h1-h3——已可见的标题不是盲区，codex r1 P3）；
/// ② 只数「直接文本」——元素自己的文本节点合计 ≥30 字。textContent 不行：它含全部
///    子孙文本，会把快照已可见的 button 文本经父容器重复计入（codex r2 P3），也会让
///    公共容器一次吞掉全部卡片的计数（codex r2 P2）；③ 不做祖先去重——按直接文本
///    计数天然无父子重复。已知边界：标题拆成多个 <30 字短 span 的卡片不计（阈值
///    信号，不求精确）；计数是「≥5 触发提示」的信号，不求精确 inventory。
const SNAPSHOT_JS: &str = "(function(){function clean(s){return (s||'').replace(/\\s+/g,' ').trim();}function cut(s,n){var a=Array.from(String(s||''));return a.length>n?a.slice(0,n).join(''):String(s||'');}var out=[];var n=0;var roles={a:'link',button:'button',input:'textbox',textarea:'textbox',select:'combobox',h1:'heading',h2:'heading',h3:'heading',img:'img'};var nodes=document.querySelectorAll('a,button,input,textarea,select,[role],[onclick],h1,h2,h3');for(var i=0;i<nodes.length&&out.length<250;i++){var el=nodes[i];var tag=el.tagName.toLowerCase();var role=el.getAttribute('role')||roles[tag]||'';var text=tag==='input'||tag==='textarea'?(el.value||el.placeholder||''):(tag==='select'?(el.selectedIndex>=0?clean(el.options[el.selectedIndex].text||''):'')||('[下拉·共'+el.options.length+'项]'):clean(el.innerText||''));var href=el.href||'';if(!text&&!href)continue;var ref=++n;try{el.setAttribute('data-rclaw-ref',ref);}catch(e){}var inv=false;try{var b=el.getBoundingClientRect();inv=(b.width===0&&b.height===0);}catch(e){}var line='['+ref+'] '+role+': '+cut(text,120);if(inv)line+='〔零尺寸〕';if(href)line+=' → '+cut(href,150);out.push(line);}var ni=0;try{var skip={SCRIPT:1,STYLE:1,NOSCRIPT:1,TEMPLATE:1};var all=document.body?document.body.querySelectorAll('*'):[];for(var j=0;j<all.length;j++){var e=all[j];if(skip[e.tagName])continue;if(e.closest&&e.closest('a,button,input,textarea,select,[role],[onclick],h1,h2,h3'))continue;var t='';for(var c=e.firstChild;c;c=c.nextSibling){if(c.nodeType===3)t+=c.nodeValue||'';}if(clean(t).length>=30)ni++;}}catch(e2){}return JSON.stringify({ok:out.length>0,text:out.length?('共 '+out.length+' 项（截前 250；〔零尺寸〕=快照时宽高均为 0 的元素，坐标点击无效、按引用可尝试页内点击；未标注不保证可见）\\n'+out.join('\\n')):'页面无可交互元素',non_interactive:ni});})()";

/// 媒体资源提取（browser_media）：img + video（含 source 子元素）+ og 元信息，
/// 按 DOM 顺序统一遍历后再限量 40 条（分开遍历会让图片先耗尽配额、视频整页
/// 丢失）。小图过滤只认「已加载内容的真实渲染尺寸」（currentSrc 为 HTTP 且
/// naturalWidth<100）——懒加载占位图的 1×1 尺寸不描述真图，不能参与否决；
/// 相对/协议相对 URL 按 document.baseURI 解析；src 为 data: 占位时回退
/// data-src 取真链——给「图文/视频推送到聊天」提供 URL 素材（snapshot 只列
/// 可交互元素，媒体 URL 只有这里拿得到）。
const MEDIA_JS: &str = "(function(){var LIMIT=40,out=[],seen={};function cut(s,n){var a=Array.from(String(s||''));return a.length>n?a.slice(0,n).join(''):String(s||'');}function abs(u){try{return new URL(u,document.baseURI).href;}catch(e){return '';}}function usable(u){u=(u||'').trim();if(!u||/^(data|blob):/i.test(u))return '';var a=abs(u);return /^https?:/.test(a)?a:'';}function push(kind,url,alt){url=usable(url);if(!url)return;var k=kind+' '+url;if(seen[k])return;seen[k]=1;if(out.length>=LIMIT)return;out.push((out.length+1)+'. ['+kind+'] '+url+(alt?(' | '+cut((alt||'').replace(/\\s+/g,' '),60)):''));}var nodes=document.querySelectorAll('img,video,meta[property=\"og:image\"],meta[property=\"og:video\"],meta[property=\"og:video:url\"]');for(var i=0;i<nodes.length;i++){var el=nodes[i];var tag=el.tagName;if(tag==='IMG'){var prim=usable(el.currentSrc)||usable(el.getAttribute('src'));var lazy=usable(el.getAttribute('data-src'));var cur=usable(el.currentSrc);var u=lazy||prim;var w=el.naturalWidth||0;if(cur&&w&&w<100&&cur===u)continue;push('图',u,el.alt||el.title||'');}else if(tag==='VIDEO'){var vc=[el.currentSrc,el.getAttribute('src')];var vu='';for(var c2=0;c2<vc.length&&!vu;c2++)vu=usable(vc[c2]);if(!vu){var ss=el.querySelectorAll('source');for(var s2=0;s2<ss.length&&!vu;s2++)vu=usable(ss[s2].getAttribute('src'));}push('视频',vu,'时长约'+Math.round(el.duration||0)+'秒');}else{var mc=el.getAttribute('content')||'';var mp=el.getAttribute('property')||'';push(/video/i.test(mp)?'视频':'og图',mc,'');}}return JSON.stringify({ok:true,text:out.length?out.join('\\n'):'页面未发现可提取的图片/视频'});})()";

/// 页面提取（browser_navigate）：引擎感知的搜索结果列表
/// （bing/baidu/google，过滤广告）+ Readability 式主文正文 + 风控/同意页
/// 检测。google 分支的摘要选择器加 gbox 兜底。
const EXTRACT_JS: &str = r##"(function () {
  var out = { title: document.title || "", url: location.href, text: "", results: [], blocked: "" };
  function clean(s) { return (s || "").replace(/\s+/g, " ").trim(); }
  // 按码点截断：String.prototype.slice 按 UTF-16 单元切，切在 emoji / 生僻字的代理对
  // 中间会留下孤立代理项，JSON.stringify 把它转义成 \udXXX，Rust 侧 serde_json 直接拒收
  // 整段结果（lone surrogate）。
  function cut(s, n) { var a = Array.from(String(s || "")); return a.length > n ? a.slice(0, n).join("") : String(s || ""); }
  function adMarked(el) {
    return !!el.querySelector("[class*='ec-'], [class*='ec_'], [class*='tuiguang'], [class*='b_ad']");
  }
  var host = location.hostname || "";
  var seen = {};
  function safeDecode(s) { try { return decodeURIComponent(s); } catch (e) { return ""; } }
  function push(title, url, snippet) {
    if (!url || seen[url]) return;
    seen[url] = true;
    out.results.push({ title: cut(clean(title), 120), url: url, snippet: cut(clean(snippet), 240) });
  }
  if (/(^|\.)bing\.com$/.test(host)) {
    var items = document.querySelectorAll("#b_results li.b_algo");
    for (var i = 0; i < items.length && out.results.length < 10; i++) {
      var li = items[i];
      if (adMarked(li)) continue;
      var a = li.querySelector("h2 a");
      if (!a) continue;
      var cap = li.querySelector(".b_caption p, .b_algoSlug, .b_caption");
      push(a.textContent, a.href, cap ? cap.textContent : "");
    }
  } else if (/(^|\.)google\.com$/.test(host)) {
    var links = document.querySelectorAll("a h3");
    for (var g = 0; g < links.length && out.results.length < 10; g++) {
      var gh = links[g];
      var ga = gh.closest("a");
      if (!ga || !ga.href) continue;
      var gurl = ga.href;
      if (gurl.indexOf("/aclk") >= 0 || gurl.indexOf("googleadservices") >= 0) continue;
      var gm = gurl.match(/^.*\/url\?q=([^&]+)/);
      if (gm) { gurl = safeDecode(gm[1]); if (!gurl) continue; }
      if (gurl.indexOf("http") !== 0) continue;
      var gbox = gh.closest("div.g") || gh.parentElement;
      var gsnip = gbox ? (gbox.querySelector(".VwiC3b") || gbox) : null;
      push(gh.textContent, gurl, gsnip ? gsnip.textContent : "");
    }
  } else if (/(^|\.)baidu\.com$/.test(host)) {
    var blinks = document.querySelectorAll("#content_left h3 a");
    for (var j = 0; j < blinks.length && out.results.length < 10; j++) {
      var a2 = blinks[j];
      var box = a2.closest(".result, .result-op, .c-container");
      if (!box || adMarked(box)) continue;
      if (/e\.baidu\.com|promotion\.baidu\.com/.test(a2.href)) continue;
      var abs = box.querySelector(".c-abstract, [class*=content-right]");
      push(a2.textContent, a2.href, abs ? abs.textContent : "");
    }
  }
  function boilerplate(el) {
    var sig = ((el.className && el.className.toString()) || "") + " " + (el.id || "");
    return /(nav|menu|footer|sidebar|comment|advert|ads?-|promo|banner|share|breadcrumb|copyright|related|recommend)/i.test(sig);
  }
  var nodes = document.querySelectorAll("article, main, [role=main]");
  if (!nodes.length) nodes = document.querySelectorAll("div, section");
  var best = null, bestScore = 0;
  for (var k = 0; k < nodes.length && k < 800; k++) {
    var node = nodes[k];
    if (boilerplate(node)) continue;
    var ps = node.querySelectorAll("p");
    var score = 0;
    for (var m = 0; m < ps.length && m < 200; m++) {
      score += Math.min(ps[m].textContent.length, 1000);
    }
    if (score > bestScore) { bestScore = score; best = node; }
  }
  var root = (best && bestScore > 200) ? best : document.body;
  var body = "";
  if (root) {
    body = root.innerText || root.textContent || "";
  }
  out.text = cut(body.replace(/[ \t]+\n/g, "\n").replace(/\n{3,}/g, "\n\n").trim(), 20000);
  var allText = (document.body && document.body.innerText) || "";
  if (/google\.[a-z.]+\/sorry/i.test(location.href) || /unusual traffic/i.test(allText)) out.blocked = "Google CAPTCHA 风控页（/sorry/）";
  else if (/^consent\./.test(location.hostname) || /before you continue/i.test(allText)) out.blocked = "同意页（consent）";
  return JSON.stringify(out);
})()"##;

// ---------------------------------------------------------------------------
// 工具面
// ---------------------------------------------------------------------------

/// 进程级共享内核：注册可能发生多次（安卓服务重启重建注册表、桌面重装配），
/// 而底层会话是进程单例（安卓 BrowserSession 静态字段 / 桌面 HEADLESS_CHILD），
/// 两个内核实例驱动同一会话会互相串页、互相关闭——首个 transport 定格复用。
static SHARED_BROWSER: std::sync::OnceLock<Arc<CdpBrowser>> = std::sync::OnceLock::new();

/// 注册 CDP 浏览器工具面：browser_* 拟人化浏览器工具（全部共享同一内核会话）。
/// 检索不设专用工具——模型直接 browser_navigate 到任意搜索引擎的结果页 URL。
/// 这是唯一的浏览器工具面；CLI/Termux 不注册（无浏览器能力）。
pub fn register(tools: &mut crate::ToolRegistry, transport: Arc<dyn DevtoolsTransport>) {
    let browser = SHARED_BROWSER
        .get_or_init(|| Arc::new(CdpBrowser::new(transport)))
        .clone();
    tools.register(Box::new(BrowserNavigateTool {
        browser: browser.clone(),
    }));
    tools.register(Box::new(BrowserSnapshotTool {
        browser: browser.clone(),
    }));
    tools.register(Box::new(BrowserExtractTool {
        browser: browser.clone(),
    }));
    tools.register(Box::new(BrowserClickTool {
        browser: browser.clone(),
    }));
    tools.register(Box::new(BrowserTypeTool {
        browser: browser.clone(),
    }));
    tools.register(Box::new(BrowserScrollTool {
        browser: browser.clone(),
    }));
    tools.register(Box::new(BrowserScreenshotTool {
        browser: browser.clone(),
    }));
    tools.register(Box::new(BrowserMediaTool {
        browser: browser.clone(),
    }));
    tools.register(Box::new(BrowserCloseTool { browser }));
}

/// 关闭共享浏览器会话（桌面可见形态切换用：先 set_visible 再关，下次任一
/// browser_* 调用/打开浏览器即以新形态重建；profile 延续，cookie 信誉保留）。
pub async fn close_shared_browser() -> Result<(), String> {
    match SHARED_BROWSER.get() {
        Some(browser) => browser.close().await.map(|_| ()),
        None => Ok(()),
    }
}

/// 共享内核句柄（命令层立即拉起浏览器窗口用；未注册返回 None）。
pub fn shared_browser() -> Option<Arc<CdpBrowser>> {
    SHARED_BROWSER.get().cloned()
}

impl CdpBrowser {
    /// 仅作废缓存的 CDP 会话连接（不关内核、不抢 op 锁）。可见形态切换用：
    /// transport.shutdown 后 manager 可能尚未退出，直接 ensure_session 会复用
    /// 已死通道——先作废，下次 session() 必以新形态重连。
    pub async fn invalidate_session(&self) {
        let mut guard = self.session.lock().await;
        *guard = None;
    }
}

/// URL 归一：无 scheme 补 https://；只收 http(s)。
fn normalize_url(url: &str) -> Result<String, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("URL 不能为空".to_string());
    }
    if url.contains("://") && !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(format!("仅支持 http(s) URL: {url}"));
    }
    Ok(
        if url.starts_with("http://") || url.starts_with("https://") {
            url.to_string()
        } else {
            format!("https://{url}")
        },
    )
}

/// 工具样板：name / description / schema / 串行安全位（共享长驻会话，保守
/// 不并发）+ execute（各工具自带）。
macro_rules! browser_tool_impl {
    ($name:ident, $tool_name:literal, $doc:expr, $execute:item) => {
        #[async_trait::async_trait]
        impl Tool for $name {
            fn name(&self) -> &str {
                $tool_name
            }
            fn description(&self) -> &str {
                $doc
            }
            fn input_schema(&self) -> Value {
                Self::input_schema_impl()
            }
            fn parallel_safe(&self) -> bool {
                false
            }
            $execute
        }
    };
}

pub struct BrowserNavigateTool {
    browser: Arc<CdpBrowser>,
}

pub struct BrowserMediaTool {
    browser: Arc<CdpBrowser>,
}

browser_tool_impl!(
    BrowserMediaTool,
    "browser_media",
    "CDP 浏览器：提取当前页面的图片/视频资源 URL（含 og 元信息；过滤小图标，按 DOM 顺序最多 40 条）。把图文/视频链接转给用户、给媒体下载/分享流程提供 URL 素材时用。只读当前页面，不导航；需要元素交互用 browser_snapshot。",
    async fn execute(&self, _input: Value) -> ToolResult {
        match self.browser.extract_media().await {
            Ok(text) => ToolResult::ok(text),
            Err(error) => ToolResult::err(error),
        }
    }
);

impl BrowserMediaTool {
    fn input_schema_impl() -> Value {
        json!({ "type": "object", "properties": {} })
    }
}

browser_tool_impl!(
    BrowserNavigateTool,
    "browser_navigate",
    "CDP 浏览器：打开 URL 并读取页面（真实 Chromium 内核，UA 与交互已拟人化，可正常访问 Google 等风控站点）。普通页返回页面标题、最终 URL 与正文文本；搜索引擎结果页 URL（引擎自由选择，如 https://www.bing.com/search?q=检索词 或 google/baidu 的搜索 URL）返回解析后的结果列表（标题/链接/摘要，广告已过滤）。站内跳转（如首页→列表页→详情页）建议带 referrer=上一页 URL，导航会携带真实 Referer（不带则等价地址栏直达，部分站点风控会拦无来源的深链直达）。命中 Google 风控页（CAPTCHA）时本调用会挂起等待人工过码（已自动通知用户并展开悬浮窗），恢复后返回结果并标注；最多等 180 秒，超时返回风控页标注——超时后不要立即重试，向用户报告即可。同意页（consent）仅标注，可用 browser_snapshot 后点按勾选框继续。需要交互（点击/输入/滚动/截图）用 browser_snapshot / browser_click / browser_type / browser_scroll / browser_screenshot。",
    async fn execute(&self, input: Value) -> ToolResult {
        let url = match input.get("url").and_then(Value::as_str) {
            Some(url) => url,
            None => return ToolResult::err("缺少参数 url"),
        };
        let referrer = match input.get("referrer").and_then(Value::as_str) {
            Some(from) if !from.trim().is_empty() => match normalize_url(from) {
                Ok(from) => Some(from),
                Err(error) => return ToolResult::err(format!("referrer 非法: {error}")),
            },
            _ => None,
        };
        match normalize_url(url) {
            Ok(url) => match self.browser.navigate_and_extract(&url, referrer.as_deref()).await {
                Ok(page) => ToolResult::ok(format_navigated_page(&page)),
                Err(error) => ToolResult::err(error),
            },
            Err(error) => ToolResult::err(error),
        }
    }
);

impl BrowserNavigateTool {
    fn input_schema_impl() -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "目标页面 URL（无 scheme 自动补 https://）" },
                "referrer": { "type": "string", "description": "可选来源页 URL（如上一页/站点首页）——携带真实 Referer，站内跳转建议传；缺省 = 无来源直达" }
            },
            "required": ["url"]
        })
    }
}

/// browser_navigate 输出：搜索引擎结果页走结构化结果列表（EXTRACT_JS 按主机名
/// 分派解析并过滤广告；SERP 的全文 dump 是噪音，不输出）；普通页走导航报告
/// （标题/最终 URL/风控标注）+ 截断正文。正文为空不报错（可能是交互页/纯媒体页），
/// 引导走 browser_snapshot。风控/同意页标注在两种形态下都保留；park 过码等待
/// 的结果说明置顶。
fn format_navigated_page(page: &PagePayload) -> String {
    let mut prefix = String::new();
    if !page.park_note.is_empty() {
        prefix.push_str(&page.park_note);
        prefix.push_str("\n\n");
    }
    if !page.results.is_empty() && looks_like_serp(&page.url) {
        let mut out = format_serp_page(page);
        if !page.blocked.is_empty() {
            push_blocked_note(&mut out, &page.blocked);
        }
        return format!("{prefix}{out}");
    }
    let mut out = format!(
        "已打开：{}\n标题：{}",
        clip_label(&page.url, PAGE_URL_MAX_CHARS),
        clip_label(&page.title, PAGE_TITLE_MAX_CHARS)
    );
    if !page.blocked.is_empty() {
        push_blocked_note(&mut out, &page.blocked);
    }
    if page.text.trim().is_empty() {
        out.push_str(
            "\n\n（页面没有可读正文——可能是交互页/纯媒体页，可用 browser_snapshot 查看可交互元素）",
        );
    } else {
        out.push('\n');
        out.push('\n');
        out.push_str(&truncate_chars(&page.text, PAGE_TEXT_MAX_CHARS));
    }
    format!("{prefix}{out}")
}

/// URL 是否为搜索引擎结果页（google.com /search、bing.com /search、
/// baidu.com /s）。EXTRACT_JS 的 SERP 解析按主机名分派，但普通内容页（如
/// docs.google.com 的文档）也可能带 h3 链接被误收集——这里按域名 label 边界
/// 与路径精确匹配二次确认，非 SERP 宁回正文。判定域必须与 EXTRACT_JS 一致。
fn looks_like_serp(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let Some(after_scheme) = lower.split("://").nth(1) else {
        return false;
    };
    let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
    let (authority, path) = after_scheme.split_at(authority_end);
    // 去 userinfo、去端口，域名按 label 边界匹配（www. / m. 子域放行，
    // notgoogle.com / notbaidu.com 这类假同尾域拒绝）。
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or(authority);
    let host_is = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
    // 路径精确匹配：/search、/s 后只允许查询串（/searching 是普通路径）。
    let path_is = |segment: &str| path == segment || path.starts_with(&format!("{segment}?"));
    if host_is("baidu.com") {
        return path_is("/s");
    }
    if host_is("google.com") || host_is("bing.com") {
        return path_is("/search");
    }
    false
}

/// 搜索引擎结果页输出：解析出的结果列表（EXTRACT_JS 上限 10 条，标题/摘要
/// 已在 JS 侧截断）。
fn format_serp_page(page: &PagePayload) -> String {
    let mut out = format!(
        "已打开：{}\n标题：{}\n\n检索结果 {} 条：",
        clip_label(&page.url, PAGE_URL_MAX_CHARS),
        clip_label(&page.title, PAGE_TITLE_MAX_CHARS),
        page.results.len()
    );
    for (index, entry) in page.results.iter().enumerate() {
        out.push_str(&format!(
            "\n\n[{}] {}",
            index + 1,
            single_line(&entry.title)
        ));
        if !entry.url.is_empty() {
            out.push_str(&format!(
                "\nURL: {}",
                clip_label(&entry.url, PAGE_URL_MAX_CHARS)
            ));
        }
        if !entry.snippet.is_empty() {
            out.push_str(&format!("\n{}", single_line(&entry.snippet)));
        }
    }
    out.push_str("\n\n（需要某条结果的正文时用 browser_navigate 打开对应 URL）");
    out
}

pub struct BrowserSnapshotTool {
    browser: Arc<CdpBrowser>,
}

browser_tool_impl!(
    BrowserSnapshotTool,
    "browser_snapshot",
    "CDP 浏览器：列出当前页面可交互元素（链接/按钮/输入框/标题），每项带 [ref] 编号。browser_click / browser_type 按 ref 定位。页面跳转后 ref 失效，需重新快照。页面存在大量非交互内容（图文卡片/数据行等）时快照尾部附盲区提示：判定页面是否为空、有没有目标内容，以 browser_extract 的提取结果为准。",
    async fn execute(&self, _input: Value) -> ToolResult {
        match self.browser.snapshot().await {
            Ok(text) => ToolResult::ok(text),
            Err(error) => ToolResult::err(error),
        }
    }
);

impl BrowserSnapshotTool {
    fn input_schema_impl() -> Value {
        json!({ "type": "object", "properties": {} })
    }
}

pub struct BrowserExtractTool {
    browser: Arc<CdpBrowser>,
}

browser_tool_impl!(
    BrowserExtractTool,
    "browser_extract",
    "CDP 浏览器：按 CSS 选择器枚举元素并读取 id、指定属性与文本（只读结构化提取）。部分站点把可点击内容渲染成无 href 的元素（如京东搜索结果页的商品卡：纯 div、商品链接只在 pure_item_link 属性里、点击走事件委托），browser_snapshot 的可交互元素清单看不到它们——用本工具按 DOM 属性取结构化数据。返回 JSON：{count, total, skip, items:[{id, text, <指定属性>…}]}，text 为去空白 innerText（截 300 字符）。skip=跳过的匹配数（无限滚动页保留早先卡片，重复提取时按已采集条数推进 skip 才能拿到新卡）；items 上限 200，超预算自动丢尾部条目并置 truncated=true。只读、不执行任何模型提供的 JS；需要交互用 browser_click/type/scroll，需要正文用 browser_navigate。",
    async fn execute(&self, input: Value) -> ToolResult {
        let Some(selector) = input.get("selector").and_then(Value::as_str) else {
            return ToolResult::err("缺少参数 selector（CSS 选择器）");
        };
        let attributes: Vec<String> = input
            .get("attributes")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let skip = input.get("skip").and_then(Value::as_u64).unwrap_or(0);
        let limit = input.get("limit").and_then(Value::as_u64).unwrap_or(100);
        let (Ok(skip), Ok(limit)) = (usize::try_from(skip), usize::try_from(limit)) else {
            return ToolResult::err("skip/limit 超出范围");
        };
        match self
            .browser
            .clone()
            .extract(selector, &attributes, skip, limit)
            .await
        {
            Ok(text) => ToolResult::ok(text),
            Err(error) => ToolResult::err(error),
        }
    }
);

impl BrowserExtractTool {
    fn input_schema_impl() -> Value {
        json!({
            "type": "object",
            "properties": {
                "selector": { "type": "string", "description": "CSS 选择器（只用于 querySelectorAll，不具执行能力）" },
                "attributes": { "type": "array", "items": { "type": "string" }, "description": "要读取的属性名列表（可选，如 [\"pure_item_link\",\"tourl\"]）" },
                "skip": { "type": "integer", "description": "跳过前 N 个匹配（可选；无限滚动页重复提取时推进此值拿新卡片）" },
                "limit": { "type": "integer", "description": "最多返回条数（可选，默认 100，上限 200）" }
            },
            "required": ["selector"]
        })
    }
}

pub struct BrowserClickTool {
    browser: Arc<CdpBrowser>,
}

browser_tool_impl!(
    BrowserClickTool,
    "browser_click",
    "CDP 浏览器：点按 snapshot 给出的 [ref] 元素（桌面/手机面板展开时是真实输入事件；手机面板收起时自动用页内点击，结果里标注）。返回点按位置与当前页面标题/URL。",
    async fn execute(&self, input: Value) -> ToolResult {
        let Some(r) = input.get("ref").and_then(Value::as_u64) else {
            return ToolResult::err("缺少参数 ref（browser_snapshot 列表里的编号）");
        };
        match u32::try_from(r) {
            Ok(r) => match self.browser.click(r).await {
                Ok(report) => ToolResult::ok(report),
                Err(error) => ToolResult::err(error),
            },
            Err(_) => ToolResult::err("ref 超出范围"),
        }
    }
);

impl BrowserClickTool {
    fn input_schema_impl() -> Value {
        json!({
            "type": "object",
            "properties": {
                "ref": { "type": "integer", "description": "browser_snapshot 列表里的 [ref] 编号" }
            },
            "required": ["ref"]
        })
    }
}

pub struct BrowserTypeTool {
    browser: Arc<CdpBrowser>,
}

browser_tool_impl!(
    BrowserTypeTool,
    "browser_type",
    "CDP 浏览器：聚焦 [ref] 输入框，先清空原内容再输入文本（IME 通路，事件完整；适合搜索框/表单）。目标若是下拉框（select，如登录页国家区号），则改为选中含指定文本的选项并派发 change（传「中国大陆」或「+86」即可）。",
    async fn execute(&self, input: Value) -> ToolResult {
        let (Some(r), Some(text)) = (
            input.get("ref").and_then(Value::as_u64),
            input.get("text").and_then(Value::as_str),
        ) else {
            return ToolResult::err("缺少参数 ref / text");
        };
        match u32::try_from(r) {
            Ok(r) => match self.browser.type_text(r, text).await {
                Ok(report) => ToolResult::ok(report),
                Err(error) => ToolResult::err(error),
            },
            Err(_) => ToolResult::err("ref 超出范围"),
        }
    }
);

impl BrowserTypeTool {
    fn input_schema_impl() -> Value {
        json!({
            "type": "object",
            "properties": {
                "ref": { "type": "integer", "description": "browser_snapshot 列表里的 [ref] 编号（输入框）" },
                "text": { "type": "string", "description": "要输入的文本（输入前先清空原内容）" }
            },
            "required": ["ref", "text"]
        })
    }
}

pub struct BrowserScrollTool {
    browser: Arc<CdpBrowser>,
}

browser_tool_impl!(
    BrowserScrollTool,
    "browser_scroll",
    "CDP 浏览器：在当前页面滚动（桌面滚轮事件；手机 attached 走触摸手势、面板收起自动用页内程序化滚动，懒加载均正常触发；结果里会标注实际采用的通路）。返回当前页面标题/URL。长页面读正文、翻找内容、往下加载更多时用。",
    async fn execute(&self, input: Value) -> ToolResult {
        let direction = input
            .get("direction")
            .and_then(Value::as_str)
            .unwrap_or("down");
        // amount 只在缺省时取默认值；显式传入的非法值（负数/小数/字符串）报错，
        // 静默回退默认会让“滑 1 格”变成“滑 5 格”这类偏差无人察觉。
        let amount = match input.get("amount") {
            None | Some(Value::Null) => 5_i64,
            Some(value) => match value.as_i64() {
                Some(n) if (1..=30).contains(&n) => n,
                _ => return ToolResult::err("amount 必须是 1-30 的整数"),
            },
        };
        let notches = match direction {
            "down" => amount,
            "up" => -amount,
            other => {
                return ToolResult::err(format!(
                    "未知 direction {other:?}（支持 up / down）"
                ))
            }
        };
        match self.browser.scroll(notches as i32).await {
            Ok(report) => ToolResult::ok(report),
            Err(error) => ToolResult::err(error),
        }
    }
);

impl BrowserScrollTool {
    fn input_schema_impl() -> Value {
        json!({
            "type": "object",
            "properties": {
                "direction": { "type": "string", "enum": ["up", "down"], "description": "滑动方向，缺省 down" },
                "amount": { "type": "integer", "minimum": 1, "maximum": 30, "description": "格数 1-30，缺省 5（一格约 120px）" }
            }
        })
    }
}

pub struct BrowserScreenshotTool {
    browser: Arc<CdpBrowser>,
}

browser_tool_impl!(
    BrowserScreenshotTool,
    "browser_screenshot",
    "CDP 浏览器：对当前页面截图（PNG，存工作区 browser/ 下）。返回文件路径，可用 read 读取或 openMedia 分享。",
    async fn execute(&self, _input: Value) -> ToolResult {
        match self.browser.screenshot().await {
            Ok(report) => ToolResult::ok(report),
            Err(error) => ToolResult::err(error),
        }
    }
);

impl BrowserScreenshotTool {
    fn input_schema_impl() -> Value {
        json!({ "type": "object", "properties": {} })
    }
}

pub struct BrowserCloseTool {
    browser: Arc<CdpBrowser>,
}

browser_tool_impl!(
    BrowserCloseTool,
    "browser_close",
    "CDP 浏览器：销毁浏览器会话并释放内存（下次使用任一 browser_* 工具自动重建）。",
    async fn execute(&self, _input: Value) -> ToolResult {
        match self.browser.close().await {
            Ok(report) => ToolResult::ok(report),
            Err(error) => ToolResult::err(error),
        }
    }
);

impl BrowserCloseTool {
    fn input_schema_impl() -> Value {
        json!({ "type": "object", "properties": {} })
    }
}

// ---------------------------------------------------------------------------
// 测试（纯函数：双端宿主都可跑）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Windows Edge 兼容开关只对 msedge.exe 生效（R47 评审 P1-1 的门控回归）。
    #[test]
    fn edge_appcontainer_compat_args_only_target_msedge() {
        let edge = std::path::Path::new(
            "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe",
        );
        let args = HeadlessChromiumTransport::edge_appcontainer_compat_args(edge);
        if cfg!(windows) {
            assert_eq!(args.len(), 1);
            assert_eq!(
                args[0].to_string_lossy(),
                "--disable-features=RendererAppContainer"
            );
        } else {
            assert!(args.is_empty());
        }
        // RCLAW_BROWSER_EXE 指向的 Edge 路径同样命中（按文件名判定）。
        // r2 复审 P2-1：样例两端均可解析（正斜杠 + 大小写变体），同一输入在
        // Windows 应带开关、非 Windows 应为空。
        let override_edge = std::path::Path::new("browsers/MsEdge.ExE");
        assert_eq!(
            HeadlessChromiumTransport::edge_appcontainer_compat_args(override_edge).len(),
            if cfg!(windows) { 1 } else { 0 }
        );
        // Chrome / Chromium 与未知文件保持默认策略：不带开关。
        let chrome =
            std::path::Path::new("C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe");
        assert!(HeadlessChromiumTransport::edge_appcontainer_compat_args(chrome).is_empty());
        let chromium = std::path::Path::new("/usr/bin/chromium");
        assert!(HeadlessChromiumTransport::edge_appcontainer_compat_args(chromium).is_empty());
        let unknown = std::path::Path::new("D:\\tools\\mybrowser.exe");
        assert!(HeadlessChromiumTransport::edge_appcontainer_compat_args(unknown).is_empty());
    }

    #[test]
    fn classify_profile_dir_distinguishes_legacy_pid_and_foreign_names() {
        assert_eq!(classify_profile_dir("rclaw-browser-profile"), Some(None));
        assert_eq!(
            classify_profile_dir("rclaw-browser-profile-120"),
            Some(Some(120))
        );
        // 非本产品命名：不碰。
        assert_eq!(classify_profile_dir("rclaw-browser-profiles"), None);
        assert_eq!(classify_profile_dir("rclaw-browser-profile-backup"), None);
        assert_eq!(classify_profile_dir("rclaw-browser-profile-[12]000"), None);
        assert_eq!(classify_profile_dir("other"), None);
    }

    // has_flag_arg 是 macOS helper（R34-05）：其它目标不存在。
    #[cfg(all(test, target_os = "macos"))]
    #[test]
    fn has_flag_arg_requires_full_argument() {
        let dir = "/tmp/rclaw-browser-profile-120";
        let flag = format!("--user-data-dir={dir}");
        // 完整实参出现：命中。
        assert!(has_flag_arg(
            &format!("--headless {flag} about:blank"),
            &flag
        ));
        // 前缀更长的兄弟目录：不得误中。
        assert!(!has_flag_arg(
            "--headless --user-data-dir=/tmp/rclaw-browser-profile-1200 about:blank",
            &flag
        ));
        // 中置出现（前随 '='，是另一开关的值的一部分）：不命中。
        assert!(!has_flag_arg(
            &format!("--foo=--user-data-dir={dir} --headless"),
            &flag
        ));
        // 引号包裹的实参：命中。
        assert!(has_flag_arg(&format!("{flag}\" --headless"), &flag));
        // 毫不相关的命令行：不命中。
        assert!(!has_flag_arg("msedge.exe --homepage about:blank", &flag));
    }

    #[test]
    fn strip_removes_requested_with_case_insensitively_and_keeps_rest() {
        let headers = json!({
            "User-Agent": "Mozilla/5.0",
            "x-requested-with": "ai.rclaw.app",
            "Accept-Language": "zh-CN",
        });
        let stripped = strip_x_requested_with(&headers);
        let map = stripped.as_object().unwrap();
        assert_eq!(map.len(), 2);
        assert!(map.get("User-Agent").is_some());
        assert!(map.get("Accept-Language").is_some());
        assert!(map
            .keys()
            .all(|k| !k.eq_ignore_ascii_case("X-Requested-With")));
    }

    #[test]
    fn strip_passes_through_missing_headers_object() {
        assert_eq!(strip_x_requested_with(&Value::Null), json!({}));
    }

    #[test]
    fn header_entries_map_to_name_value_pairs() {
        let entries = header_entries(&json!({ "A": "1", "B": "2" }));
        let list = entries.as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert!(list
            .iter()
            .all(|e| e.get("name").is_some() && e.get("value").is_some()));
    }

    #[test]
    fn login_browser_endpoint_must_match_owned_loopback_port_and_browser_path() {
        let body = |url| json!({ "webSocketDebuggerUrl": url }).to_string();
        assert_eq!(
            browser_ws_path(
                &body("ws://127.0.0.1:9222/devtools/browser/instance-42"),
                9222,
            ),
            Ok("/devtools/browser/instance-42".to_string())
        );
        for wrong in [
            "ws://127.0.0.1:9223/devtools/browser/instance-42",
            "ws://localhost:9222/devtools/browser/instance-42",
            "ws://127.0.0.1:9222/devtools/page/instance-42",
            "ws://127.0.0.1:9222/devtools/browser/instance-42/extra",
            "ws://127.0.0.1:9222/devtools/browser/instance-42?other",
        ] {
            assert!(browser_ws_path(&body(wrong), 9222).is_err());
        }
        assert!(devtools_path_segment("page-42"));
        assert!(!devtools_path_segment("page-42/other"));
    }

    #[test]
    fn pick_page_target_skips_non_page_entries() {
        let body = r#"[
            {"description":"","devtoolsFrontendUrl":"x","id":"SW1","type":"service_worker","url":"https://sw"},
            {"description":"","id":"PAGE1","type":"page","title":"Google","url":"https://www.google.com/"},
            {"description":"","id":"PAGE2","type":"page","title":"Other","url":"https://other/"}
        ]"#;
        assert_eq!(pick_page_target(body).unwrap(), "PAGE1");
    }

    #[test]
    fn pick_page_target_errors_when_no_page() {
        let body = r#"[{"id":"SW1","type":"service_worker","url":"https://sw"}]"#;
        assert!(pick_page_target(body).is_err());
        assert!(pick_page_target("not json").is_err());
    }

    #[test]
    fn pick_page_target_skips_tauri_ui_and_prefers_about_blank() {
        // 调试开关暴露进程内所有 WebView：Tauri 主界面（排在最前）必须跳过，
        // 会话 WebView 初始态是 about:blank，优先选中。
        let body = r#"[
            {"id":"UI","type":"page","title":"RClaw","url":"http://tauri.localhost/"},
            {"id":"BLANK","type":"page","title":"","url":"about:blank"}
        ]"#;
        assert_eq!(pick_page_target(body).unwrap(), "BLANK");
    }

    #[test]
    fn pick_page_target_falls_back_to_non_app_ui_page() {
        // 会话已在导航后：没有 about:blank，取剩下的非应用界面 page。
        let body = r#"[
            {"id":"UI","type":"page","title":"RClaw","url":"https://tauri.localhost/"},
            {"id":"PAGE","type":"page","title":"Google","url":"https://www.google.com/search?q=1"}
        ]"#;
        assert_eq!(pick_page_target(body).unwrap(), "PAGE");

        // 只剩应用界面 = 找不到会话 target。
        let only_ui = r#"[{"id":"UI","type":"page","title":"RClaw","url":"tauri://localhost"}]"#;
        assert!(pick_page_target(only_ui).is_err());
    }

    #[test]
    fn normalize_url_adds_scheme_and_rejects_non_http() {
        assert_eq!(
            normalize_url("www.google.com/search?q=1").unwrap(),
            "https://www.google.com/search?q=1"
        );
        assert_eq!(
            normalize_url("http://example.com").unwrap(),
            "http://example.com"
        );
        assert!(normalize_url("ftp://x").is_err());
        assert!(normalize_url("  ").is_err());
    }

    #[test]
    fn humanize_ua_strips_headless_and_webview_markers() {
        // 桌面无头实例：HeadlessChrome → Chrome。
        assert_eq!(
            humanize_ua(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                 (KHTML, like Gecko) HeadlessChrome/120.0.0.0 Safari/537.36"
            ),
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36"
        );
        // 安卓 WebView：`; wv` 标记摘除，其余不动。
        assert_eq!(
            humanize_ua(
                "Mozilla/5.0 (Linux; Android 13; Pixel 7; wv) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/120.0.0.0 Mobile Safari/537.36"
            ),
            "Mozilla/5.0 (Linux; Android 13; Pixel 7) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/120.0.0.0 Mobile Safari/537.36"
        );
        // 普通浏览器 UA 原样保留。
        let normal = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
                      (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
        assert_eq!(humanize_ua(normal), normal);
    }

    #[test]
    fn user_agent_metadata_parses_chrome_edge_and_android() {
        let desktop = user_agent_metadata(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/120.0.6099.130 Safari/537.36",
        )
        .unwrap();
        assert_eq!(desktop["brands"][1]["version"], "120");
        assert_eq!(desktop["brands"][2]["brand"], "Google Chrome");
        assert_eq!(desktop["fullVersion"], "120.0.6099.130");
        assert_eq!(desktop["fullVersionList"][2]["version"], "120.0.6099.130");
        // 平台/OS 版本/架构全部考证自 UA 本身（跨编译平台确定性）。
        assert_eq!(desktop["platform"], "Windows");
        assert_eq!(desktop["platformVersion"], "10.0.0");
        assert_eq!(desktop["architecture"], "x86");
        assert_eq!(desktop["mobile"], false);
        // 合成值必须能过 CDP 必填键校验（否则覆写会被整个拒绝）。
        assert!(valid_ua_metadata(&desktop));

        // Edge：品牌与完整版本跟 Edg/ 走。
        let edge = user_agent_metadata(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36 Edg/120.0.2420.65",
        )
        .unwrap();
        assert_eq!(edge["brands"][2]["brand"], "Microsoft Edge");
        assert_eq!(edge["fullVersion"], "120.0.2420.65");

        // 安卓：手机 UA 带 Mobile 令牌 → mobile=true；OS 版本与机型取自 UA
        // 括号段；架构 UA 未写则留空不编造。
        let android = user_agent_metadata(
            "Mozilla/5.0 (Linux; Android 13; Pixel 7) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/120.0.0.0 Mobile Safari/537.36",
        )
        .unwrap();
        assert_eq!(android["mobile"], true);
        assert_eq!(android["platform"], "Android");
        assert_eq!(android["platformVersion"], "13.0.0");
        assert_eq!(android["model"], "Pixel 7");
        assert_eq!(android["architecture"], "");

        // 真实 WebView 格式：多段 OS 版本不重复补零；Build 指纹不进 model；
        // 无 Mobile 令牌（平板形态）→ mobile=false。
        let webview = user_agent_metadata(
            "Mozilla/5.0 (Linux; Android 8.1.0; SM-G970F Build/QQ3A.190805.037; wv) \
             AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/120.0.0.0 \
             Mobile Safari/537.36",
        )
        .unwrap();
        assert_eq!(webview["platformVersion"], "8.1.0");
        assert_eq!(webview["model"], "SM-G970F");
        assert_eq!(webview["mobile"], true);
        let tablet = user_agent_metadata(
            "Mozilla/5.0 (Linux; Android 13; SM-X710) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
        )
        .unwrap();
        assert_eq!(tablet["mobile"], false);

        // 无机型的预览版 WebView UA：只有 Build 指纹，model 应为空。
        let preview = user_agent_metadata(
            "Mozilla/5.0 (Linux; Android 16; Build/BP22.250325.007; wv)              AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/120.0.0.0              Mobile Safari/537.36",
        )
        .unwrap();
        assert_eq!(preview["model"], "");

        // 非 Chromium UA 解析不出版本：不给元数据（覆写降级为只改 UA 字符串）。
        assert!(user_agent_metadata("Mozilla/5.0 (X11; Linux) Gecko/1.0").is_none());
    }

    #[test]
    fn valid_ua_metadata_requires_cdp_contract_keys() {
        assert!(!valid_ua_metadata(&serde_json::json!({})));
        // 缺任一必填键（如 Permissions-Policy 削减后的高熵应答）都不可用。
        let partial = serde_json::json!({
            "brands": [{ "brand": "Chromium", "version": "120" }],
            "platform": "Android",
            "platformVersion": "13.0.0",
            "architecture": "arm",
            "model": "",
            "mobile": true,
            // fullVersionList 缺失
        });
        assert!(!valid_ua_metadata(&partial));
        // brands 空数组同样不可用。
        let empty_brands = serde_json::json!({
            "brands": [],
            "platform": "Windows",
            "platformVersion": "10.0.0",
            "architecture": "x86",
            "model": "",
            "mobile": false,
            "fullVersionList": [],
        });
        assert!(!valid_ua_metadata(&empty_brands));
    }

    #[test]
    fn looks_like_serp_matches_search_paths_only() {
        assert!(looks_like_serp("https://www.bing.com/search?q=x"));
        assert!(looks_like_serp("https://www.google.com/search?q=x"));
        assert!(looks_like_serp("https://m.baidu.com/s?wd=x"));
        assert!(looks_like_serp("https://bing.com/search"));
        // 普通内容页：即使被 EXTRACT_JS 收集到 h3 链接也不按 SERP 输出。
        assert!(!looks_like_serp(
            "https://docs.google.com/document/d/1/edit"
        ));
        assert!(!looks_like_serp("https://www.bing.com/images/feed"));
        assert!(!looks_like_serp("https://example.com/search"));
        assert!(!looks_like_serp("not a url"));
        // 假同尾域与路径前缀误伤：label/路径必须有边界。
        assert!(!looks_like_serp("https://notgoogle.com/searching/article"));
        assert!(!looks_like_serp("https://notbaidu.com/s"));
        assert!(!looks_like_serp("https://www.bing.com/searching/x"));
    }

    #[test]
    fn ua_is_mobile_selects_event_vocabulary() {
        // Android（手机/平板 UA 一律触屏词汇）；桌面无头/普通桌面 UA 鼠标词汇。
        assert!(ua_is_mobile(
            "Mozilla/5.0 (Linux; Android 10; V1911A) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/83.0.4103.106 Mobile Safari/537.36"
        ));
        assert!(ua_is_mobile(
            "Mozilla/5.0 (Linux; Android 13; SM-X710) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36"
        ));
        assert!(!ua_is_mobile(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36"
        ));
        assert!(!ua_is_mobile(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
             (KHTML, like Gecko) HeadlessChrome/120.0.0.0 Safari/537.36"
        ));
    }

    #[test]
    fn navigated_page_prefixes_park_note() {
        // park 过码等待的结果说明置顶（恢复/超时两种），后续形态不被破坏。
        let mut page = serp_payload("https://www.bing.com/search?q=x");
        page.park_note = "已通过人工过码（等待 12 秒），页面已恢复。".into();
        let out = format_navigated_page(&page);
        assert!(out.starts_with("已通过人工过码"), "{out}");
        assert!(out.contains("检索结果 1 条"), "{out}");

        let mut timeout = serp_payload("https://www.google.com/sorry/index");
        timeout.results.clear();
        timeout.blocked = "Google CAPTCHA 风控页（/sorry/）".into();
        timeout.park_note = "已通知用户人工过码，但等待 180 秒仍未通过".into();
        let out = format_navigated_page(&timeout);
        assert!(out.starts_with("已通知用户人工过码"), "{out}");
        assert!(out.contains("检测到Google CAPTCHA"), "{out}");

        // 未 park（空标注）不引入多余前缀。
        let page = serp_payload("https://www.bing.com/search?q=x");
        assert!(format_navigated_page(&page).starts_with("已打开："));
    }

    fn serp_payload(url: &str) -> PagePayload {
        PagePayload {
            title: "search - 搜索".into(),
            url: url.into(),
            text: "SERP 全文噪音".into(),
            results: vec![SearchEntry {
                title: "结果一".into(),
                url: "https://example.com/a".into(),
                snippet: "摘要".into(),
            }],
            blocked: String::new(),
            park_note: String::new(),
        }
    }

    #[test]
    fn navigated_page_formats_serp_with_blocked_note() {
        // SERP + 风控标注同时存在：标注不能丢。
        let mut page = serp_payload("https://www.bing.com/search?q=x");
        page.blocked = "同意页（consent）".into();
        let out = format_navigated_page(&page);
        assert!(out.contains("检索结果 1 条"), "{out}");
        assert!(out.contains("结果一"), "{out}");
        assert!(out.contains("检测到同意页"), "{out}");
    }

    #[test]
    fn navigated_page_keeps_article_for_non_serp_pages() {
        // docs.google.com 带标题链接被误收集时：按路径二次确认，仍走正文形态。
        let mut page = serp_payload("https://docs.google.com/document/d/1/edit");
        page.text = "文档正文".into();
        let out = format_navigated_page(&page);
        assert!(out.contains("文档正文"), "{out}");
        assert!(!out.contains("检索结果"), "{out}");

        // 空正文 + 无结果：给交互引导而非报错。
        let empty = PagePayload {
            title: "t".into(),
            url: "https://example.com".into(),
            text: String::new(),
            results: vec![],
            blocked: String::new(),
            park_note: String::new(),
        };
        let out = format_navigated_page(&empty);
        assert!(out.contains("browser_snapshot"), "{out}");
    }

    /// connect 必败传输：单测只验参数校验路径（不真拉浏览器）。
    struct UnreachableTransport;

    #[async_trait::async_trait]
    impl DevtoolsTransport for UnreachableTransport {
        async fn connect(&self) -> Result<(RawStream, String), String> {
            Err("unreachable".into())
        }
        async fn shutdown(&self) -> Result<(), String> {
            Ok(())
        }
        async fn capture_screenshot(
            &self,
            _session: &Session,
            _dest: &std::path::Path,
        ) -> Result<String, String> {
            Err("unreachable".into())
        }
        fn screenshot_dir(&self) -> std::path::PathBuf {
            std::env::temp_dir()
        }
    }

    #[tokio::test]
    async fn scroll_rejects_invalid_amount_before_touching_browser() {
        let tool = BrowserScrollTool {
            browser: Arc::new(CdpBrowser::new(Arc::new(UnreachableTransport))),
        };
        for bad in [-1i64, 0, 31] {
            let result = tool.execute(serde_json::json!({ "amount": bad })).await;
            assert!(result.is_error, "{bad}");
            assert!(result.content.contains("1-30"), "{bad}: {}", result.content);
        }
        let result = tool.execute(serde_json::json!({ "amount": "很多" })).await;
        assert!(result.is_error);
        // 缺省值放行（后续 connect 失败与参数校验无关，错误来自传输层）。
        let result = tool.execute(serde_json::json!({})).await;
        assert!(result.is_error);
        assert!(result.content.contains("unreachable"));
    }

    #[test]
    fn snapshot_hint_appended_only_above_threshold() {
        let base = "共 3 项\n[1] link: 示例".to_string();
        // 字段缺失（旧内核返回体不含 non_interactive）与阈值下：原文返回。
        assert_eq!(append_snapshot_hint(base.clone(), None), base);
        assert_eq!(append_snapshot_hint(base.clone(), Some(0)), base);
        assert_eq!(append_snapshot_hint(base.clone(), Some(4)), base);
        // 阈值上：保留原文、附提示，提示点名 browser_extract 与数量。
        let above = append_snapshot_hint(base.clone(), Some(12));
        assert!(above.starts_with(&base));
        assert!(above.contains("browser_extract"), "{above}");
        assert!(above.contains("12"), "{above}");
    }
}

/// 无头测试串行锁：#[ignore] 测试并行跑时共用全局子进程登记与
/// kill_headless_processes 全局清理，互相杀浏览器会出假失败——必须串行。
#[cfg(test)]
static HEADLESS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 本机真浏览器的端到端冒烟（需装 Chrome/Edge，默认跳过）：
/// cargo test -p rclaw-tools cdp_browser -- --ignored
#[test]
#[ignore = "需要本机 Chrome/Edge（会拉起真实无头进程并访问外网）"]
fn headless_browser_end_to_end_smoke() {
    // 无论成败（含 panic 展开丢弃 future）都要杀掉无头浏览器：其一不留孤儿
    // 锁 profile，其二 Edge 的子进程继承了测试进程的 stdout 管道，不杀会把
    // 外层 shell 任务挂到天荒地老。
    struct KillBrowserOnDrop;
    impl Drop for KillBrowserOnDrop {
        fn drop(&mut self) {
            kill_headless_processes();
        }
    }
    let _serial = HEADLESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    // launch_blocking 的 stderr 读线程会在内核存活期间阻塞在 lines() 上：
    // panic / 失败路径下 runtime drop 会等阻塞线程，必须限时关停（泄漏一条
    // 读线程无害——进程退出即回收）。
    let outcome: Result<(), String> = rt.block_on(async {
        let _guard = KillBrowserOnDrop;
        let transport = HeadlessChromiumTransport::new(std::env::temp_dir());
        let browser = CdpBrowser::new(Arc::new(transport) as Arc<dyn DevtoolsTransport>);
        eprintln!("[cdp] navigate example.com…");
        let page = browser
            .navigate_and_extract("https://example.com", None)
            .await?;
        eprintln!(
            "[cdp] navigate 完成: {}（{} 字符正文）",
            page.url,
            page.text.chars().count()
        );
        assert!(page.url.contains("example"), "{:?}", page.url);
        assert!(!page.text.is_empty(), "正文为空");
        eprintln!("[cdp] snapshot…");
        let snapshot = browser.snapshot().await?;
        eprintln!("[cdp] snapshot 完成（{} 字符）", snapshot.chars().count());
        assert!(!snapshot.is_empty());
        browser.close().await?;
        Ok(())
    });
    rt.shutdown_timeout(Duration::from_millis(500));
    if let Err(error) = outcome {
        panic!("{error}");
    }
}

#[cfg(test)]
impl CdpBrowser {
    /// 测试助手：导航到 URL（data: 即可）后取快照。锁分段持有——navigate_wait
    /// 与 snapshot 各自取 op 锁，静态测试页两步之间无变化。
    async fn snapshot_after_load(&self, url: &str) -> Result<String, String> {
        {
            let _op = self.op.lock().await;
            self.navigate_wait(url, None, Duration::from_secs(20))
                .await?;
        }
        self.snapshot().await
    }

    /// 测试助手：仅导航（滚动测试用——滚动自身取 op 锁）。
    async fn navigate_only(&self, url: &str) -> Result<(), String> {
        let _op = self.op.lock().await;
        self.navigate_wait(url, None, Duration::from_secs(20))
            .await
            .map(|_| ())
    }
}

/// data: URL 编码（页面内嵌 HTML，免起本地服务；中文按 UTF-8 百分号编码）。
#[cfg(test)]
fn data_url(html: &str) -> String {
    let mut out = String::from("data:text/html;charset=utf-8,");
    for b in html.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 盲区提示双向无头验证（提交 24dcbe0 的判定条件回归，codex r1 P2/P3）：
/// A. 仿京东卡片页（12 张非叶卡片：div+img+30 字 span 标题）→ 必须附提示
///    （旧实现的 childElementCount>0 跳过非叶节点会漏计成 0）；
/// B. 普通表单页 → 不得附提示；
/// C. 纯长标题 h2 页 → 不得附提示（h1-h3 在快照收录集合内，不是盲区——
///    旧实现的排除表缺 h1-h3 会误报）。
#[test]
#[ignore = "需要本机 Chrome/Edge（会拉起真实无头进程）"]
fn headless_snapshot_hint_jd_cards_vs_form_page() {
    struct KillBrowserOnDrop;
    impl Drop for KillBrowserOnDrop {
        fn drop(&mut self) {
            kill_headless_processes();
        }
    }
    let _serial = HEADLESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let outcome: Result<(), String> = rt.block_on(async {
        let _guard = KillBrowserOnDrop;
        let transport = HeadlessChromiumTransport::new(std::env::temp_dir());
        let browser = CdpBrowser::new(Arc::new(transport) as Arc<dyn DevtoolsTransport>);

        let title = "小米 MIX Flip 2 贝壳白 12+256 骁龙8至尊版 1.5K 内屏 5000万像素";
        // A1 直排文本形态（codex r1 P2 回归点）：标题直接躺在带 img 的非叶 div
        // 里——childElementCount>0 跳过非叶节点的旧实现会漏计成 0。
        let cards: String = (0..12)
            .map(|i| {
                format!(
                    r#"<div id="link_1001234567{i:02}" pure_item_link="https://item.m.jd.com/product/1001234567{i:02}.html"><img alt="">{title}</div>"#
                )
            })
            .collect();
        // 公共容器包裹（codex r3）：textContent+祖先去重的错误实现会把容器计 1
        // 吞掉全部卡片、提示消失——本断言拦住该回归。
        let snapshot = browser
            .snapshot_after_load(&data_url(&format!(
                "<html><body><div id=\"wrap\">{cards}</div></body></html>"
            )))
            .await?;
        assert!(
            snapshot.contains("非交互内容") && snapshot.contains("browser_extract"),
            "直排文本卡片页必须附盲区提示: {snapshot}"
        );
        // A2 span 形态（真机京东卡片的常见结构）：标题在 span 里，span 自身计 1。
        let cards: String = (0..12)
            .map(|i| {
                format!(
                    r#"<div id="link_1001234568{i:02}" pure_item_link="https://item.m.jd.com/product/1001234568{i:02}.html"><img alt=""><span>{title}</span></div>"#
                )
            })
            .collect();
        let snapshot = browser
            .snapshot_after_load(&data_url(&format!(
                "<html><body><div id=\"wrap\">{cards}</div></body></html>"
            )))
            .await?;
        assert!(
            snapshot.contains("非交互内容"),
            "span 卡片页必须附盲区提示: {snapshot}"
        );

        let form = "<html><body><form><input placeholder='搜索'><button>提交</button>\
                    <select><option>选项</option></select><label>备注</label>\
                    <textarea></textarea></form></body></html>";
        let snapshot = browser.snapshot_after_load(&data_url(form)).await?;
        assert!(
            !snapshot.contains("非交互内容"),
            "表单页不得附盲区提示: {snapshot}"
        );

        let headings: String = (0..6)
            .map(|i| format!("<h2>第 {i} 节 标题文本足够长以满足三十字门槛的判定条件示例内容</h2>"))
            .collect();
        let snapshot = browser
            .snapshot_after_load(&data_url(&format!(
                "<html><body>{headings}</body></html>"
            )))
            .await?;
        assert!(
            !snapshot.contains("非交互内容"),
            "h2 标题在快照收录集合内，不得计入盲区: {snapshot}"
        );

        // D 负例（codex r3）：快照已可见的 button 长文本，经父容器 textContent
        // 重复计入盲区是 r2-P3 回归——textContent 实现会在此误报，直接文本实现不计。
        let wrapped_buttons: String = (0..6)
            .map(|i| {
                format!(
                    "<div><button>第 {i} 个确认按钮的说明文本足够长以满足三十字门槛判定条件示例</button></div>"
                )
            })
            .collect();
        let snapshot = browser
            .snapshot_after_load(&data_url(&format!(
                "<html><body>{wrapped_buttons}</body></html>"
            )))
            .await?;
        assert!(
            !snapshot.contains("非交互内容"),
            "已可见 button 文本不得经父容器计入盲区: {snapshot}"
        );

        browser.close().await?;
        Ok(())
    });
    rt.shutdown_timeout(Duration::from_millis(500));
    if let Err(error) = outcome {
        panic!("{error}");
    }
}

/// 快照可见性标注双向无头验证（与 click 的 0×0 口径一致，2026-10-23 华为真机
/// 京东详情页实踩）：折叠/未渲染元素照常收录但标〔零尺寸〕，可见元素不带标注
/// ——agent 在快照阶段就知道哪些 ref 坐标点击无效，不必拿必败 ref 去点。
#[test]
#[ignore = "需要本机 Chrome/Edge（会拉起真实无头进程）"]
fn headless_snapshot_annotates_invisible_elements() {
    struct KillBrowserOnDrop;
    impl Drop for KillBrowserOnDrop {
        fn drop(&mut self) {
            kill_headless_processes();
        }
    }
    let _serial = HEADLESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let outcome: Result<(), String> = rt.block_on(async {
        let _guard = KillBrowserOnDrop;
        let transport = HeadlessChromiumTransport::new(std::env::temp_dir());
        let browser = CdpBrowser::new(Arc::new(transport) as Arc<dyn DevtoolsTransport>);

        let page = "<html><body>\
                    <button>可见按钮</button>\
                    <button style=\"display:none\">隐藏按钮</button>\
                    <a href=\"https://example.com/hidden\" style=\"display:none\">隐藏链接</a>\
                    </body></html>";
        let snapshot = browser.snapshot_after_load(&data_url(page)).await?;

        assert!(
            snapshot.contains("隐藏按钮〔零尺寸〕"),
            "折叠元素必须带〔零尺寸〕标注: {snapshot}"
        );
        assert!(
            snapshot.contains("隐藏链接〔零尺寸〕"),
            "折叠链接必须带〔零尺寸〕标注: {snapshot}"
        );
        assert!(
            snapshot.contains("[1] button: 可见按钮"),
            "可见元素行存在: {snapshot}"
        );
        assert!(
            !snapshot.contains("可见按钮〔零尺寸〕"),
            "可见元素不得误标: {snapshot}"
        );
        assert!(
            snapshot.contains("〔零尺寸〕=快照时宽高均为 0 的元素"),
            "快照头必须带标注图例: {snapshot}"
        );

        browser.close().await?;
        Ok(())
    });
    rt.shutdown_timeout(Duration::from_millis(500));
    if let Err(error) = outcome {
        panic!("{error}");
    }
}

/// 主滚动链到界后的内部容器换链无头验证（2026-10-23 华为真机 JD 详情页 0px 卡死
/// 形态）：主文档无溢出、可视内部滚动容器在落点祖先链之外——旧实现整链 END
/// 0px 收场；现实现 sweep 换链后继续滚满请求位移。
#[test]
#[ignore = "需要本机 Chrome/Edge（会拉起真实无头进程）"]
fn headless_scroll_adopts_inner_container_when_root_capped() {
    struct KillBrowserOnDrop;
    impl Drop for KillBrowserOnDrop {
        fn drop(&mut self) {
            kill_headless_processes();
        }
    }
    let _serial = HEADLESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let outcome: Result<(), String> = rt.block_on(async {
        let _guard = KillBrowserOnDrop;
        let transport = HeadlessChromiumTransport::new(std::env::temp_dir());
        let browser = CdpBrowser::new(Arc::new(transport) as Arc<dyn DevtoolsTransport>);
        let page = "<html><body style=\"margin:0\">\
                    <div style=\"height:60vh\">首屏占位（主文档无溢出，落点祖先链无滚动容器）</div>\
                    <div style=\"height:0;overflow:hidden\">\
                    <div style=\"height:500px;overflow-y:auto\">\
                    <div style=\"height:3000px\">被裁剪的幽灵（在有效容器之前——\
                    clipped 残留毒化回归钉，codex r22）</div></div></div>\
                    <div id=\"inner\" style=\"height:200px;overflow-y:auto\">\
                    <div style=\"height:3000px\">内部超长内容</div></div>\
                    </body></html>";
        browser.navigate_only(&data_url(page)).await?;
        // 离屏移动通路（agent 自主驱动形态）：跳过手势、直接页内程序化滚动。
        // 必须在导航后置位——session() 建连时会按会话 UA 重写该标志（无头 = 桌面
        // UA 会把它翻回 false）。
        browser
            .mobile_input
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let report = browser.scroll(3).await?;
        assert!(
            report.contains("主滚动链已到界，已切换内部可视滚动容器"),
            "必须换链到内部容器: {report}"
        );
        assert!(!report.contains("仍有"), "换链后应滚满请求位移: {report}");
        assert!(report.contains("实际位移 360px/请求 360px"), "{report}");

        browser.close().await?;
        Ok(())
    });
    rt.shutdown_timeout(Duration::from_millis(500));
    if let Err(error) = outcome {
        panic!("{error}");
    }
}

/// overscroll-contain 边界不换链（codex r9）：contain 面板到界后 sweep 被禁止
/// ——不得滚它背后的背景滚动容器（链截断标志 = 页面声明的滚动边界）。
#[test]
#[ignore = "需要本机 Chrome/Edge（会拉起真实无头进程）"]
fn headless_scroll_respects_overscroll_contain_boundary() {
    struct KillBrowserOnDrop;
    impl Drop for KillBrowserOnDrop {
        fn drop(&mut self) {
            kill_headless_processes();
        }
    }
    let _serial = HEADLESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let outcome: Result<(), String> = rt.block_on(async {
        let _guard = KillBrowserOnDrop;
        let transport = HeadlessChromiumTransport::new(std::env::temp_dir());
        let browser = CdpBrowser::new(Arc::new(transport) as Arc<dyn DevtoolsTransport>);

        let page = "<html><body style=\"margin:0\">\
                    <div style=\"height:100vh;overflow-y:auto\">\
                    <div style=\"height:3000px\">背景长内容（无 contain 的可滚背景）</div></div>\
                    <div style=\"position:fixed;left:25%;top:40%;width:50%;height:200px;\
                    overflow-y:auto;overscroll-behavior-y:contain\">\
                    <div style=\"height:100px\">边界面板（内容不超高，已到界）</div></div>\
                    </body></html>";
        browser.navigate_only(&data_url(page)).await?;
        browser
            .mobile_input
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let report = browser.scroll(3).await?;
        assert!(
            !report.contains("已切换内部可视滚动容器"),
            "contain 边界后不得 sweep 换链: {report}"
        );
        assert!(
            report.contains("仍有"),
            "contain 链到界应如实上报缺口: {report}"
        );

        browser.close().await?;
        Ok(())
    });
    rt.shutdown_timeout(Duration::from_millis(500));
    if let Err(error) = outcome {
        panic!("{error}");
    }
}

/// 被祖先裁剪的容器不得入选换链（codex r12）：height:0 + overflow:hidden 父级里
/// 的大滚动器 rect 仍在视口内、visibility 仍 visible，但内容完全不可见——sweep
/// 必须跳过它，宁可如实上报缺口也不虚报位移。
#[test]
#[ignore = "需要本机 Chrome/Edge（会拉起真实无头进程）"]
fn headless_scroll_sweep_skips_clipped_containers() {
    struct KillBrowserOnDrop;
    impl Drop for KillBrowserOnDrop {
        fn drop(&mut self) {
            kill_headless_processes();
        }
    }
    let _serial = HEADLESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let outcome: Result<(), String> = rt.block_on(async {
        let _guard = KillBrowserOnDrop;
        let transport = HeadlessChromiumTransport::new(std::env::temp_dir());
        let browser = CdpBrowser::new(Arc::new(transport) as Arc<dyn DevtoolsTransport>);

        let page = "<html><body style=\"margin:0\">\
                    <div style=\"height:60vh\">首屏占位（主文档无溢出）</div>\
                    <div style=\"height:0;overflow:hidden\">\
                    <div id=\"ghost\" style=\"height:500px;overflow-y:auto\">\
                    <div style=\"height:3000px\">被裁剪的幽灵滚动容器</div></div></div>\
                    <div style=\"height:0;contain:strict\">\
                    <div style=\"height:500px;overflow-y:auto\">\
                    <div style=\"height:3000px\">contain:strict 裁剪的幽灵容器</div></div></div>\
                    <div style=\"height:200px;overflow-y:auto;opacity:0\">\
                    <div style=\"height:3000px\">全透明幽灵容器（codex r19）</div></div>\
                    </body></html>";
        browser.navigate_only(&data_url(page)).await?;
        browser
            .mobile_input
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let report = browser.scroll(3).await?;
        assert!(
            !report.contains("已切换内部可视滚动容器"),
            "被裁剪容器不得入选换链: {report}"
        );
        assert!(
            report.contains("仍有"),
            "无合格容器应如实上报缺口: {report}"
        );

        browser.close().await?;
        Ok(())
    });
    rt.shutdown_timeout(Duration::from_millis(500));
    if let Err(error) = outcome {
        panic!("{error}");
    }
}

/// 方向容量过滤（codex r14）：已在请求方向到底的大容器不得压过还能滚的可见
/// 小容器——sweep 必须选中后者并滚满请求位移。
#[test]
#[ignore = "需要本机 Chrome/Edge（会拉起真实无头进程）"]
fn headless_scroll_sweep_prefers_directional_capacity() {
    struct KillBrowserOnDrop;
    impl Drop for KillBrowserOnDrop {
        fn drop(&mut self) {
            kill_headless_processes();
        }
    }
    let _serial = HEADLESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let outcome: Result<(), String> = rt.block_on(async {
        let _guard = KillBrowserOnDrop;
        let transport = HeadlessChromiumTransport::new(std::env::temp_dir());
        let browser = CdpBrowser::new(Arc::new(transport) as Arc<dyn DevtoolsTransport>);

        let page = "<html><body style=\"margin:0\">\
                    <div style=\"height:60vh\">首屏占位（主文档无溢出）</div>\
                    <div id=\"big\" style=\"height:200px;overflow-y:auto\">\
                    <div style=\"height:3000px\">大容器（脚本把它滚到底，方向容量 0）</div></div>\
                    <div id=\"small\" style=\"height:100px;overflow-y:auto\">\
                    <div style=\"height:900px\">小容器（方向容量充足）</div></div>\
                    <script>document.getElementById('big').scrollTop=9999;</script>\
                    </body></html>";
        browser.navigate_only(&data_url(page)).await?;
        browser
            .mobile_input
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let report = browser.scroll(3).await?;
        assert!(
            report.contains("已切换内部可视滚动容器"),
            "必须换链到有方向容量的容器: {report}"
        );
        assert!(report.contains("实际位移 360px/请求 360px"), "{report}");

        browser.close().await?;
        Ok(())
    });
    rt.shutdown_timeout(Duration::from_millis(500));
    if let Err(error) = outcome {
        panic!("{error}");
    }
}

/// 被裁剪滚动器的 fixed 直接子命中不计数（codex r38）：滚动器被 0 高祖先
/// 完全裁剪，其内一个覆盖采样点的 viewport-fixed 子元素逃逸裁剪——若 fixed
/// 命中不排除，sweep 会采纳不可见滚动器并虚报位移。
#[test]
#[ignore = "需要本机 Chrome/Edge（会拉起真实无头进程）"]
fn headless_scroll_sweep_skips_clipped_scroller_with_fixed_child() {
    struct KillBrowserOnDrop;
    impl Drop for KillBrowserOnDrop {
        fn drop(&mut self) {
            kill_headless_processes();
        }
    }
    let _serial = HEADLESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let outcome: Result<(), String> = rt.block_on(async {
        let _guard = KillBrowserOnDrop;
        let transport = HeadlessChromiumTransport::new(std::env::temp_dir());
        let browser = CdpBrowser::new(Arc::new(transport) as Arc<dyn DevtoolsTransport>);

        let page = "<html><body style=\"margin:0\">                    <div style=\"height:60vh\">首屏占位（主文档无溢出）</div>                    <div style=\"height:0;overflow:hidden\">                    <div style=\"height:500px;overflow-y:auto\">                    <div style=\"height:2000px;position:fixed;top:250px;left:0;width:100%;height:300px\">                    逃逸裁剪的 fixed 内容（盖住采样点）</div></div></div>                    </body></html>";
        browser.navigate_only(&data_url(page)).await?;
        browser
            .mobile_input
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let report = browser.scroll(3).await?;
        assert!(
            !report.contains("已切换内部可视滚动容器"),
            "fixed 子命中不得为被裁剪滚动器背书: {report}"
        );
        assert!(report.contains("仍有"), "{report}");

        browser.close().await?;
        Ok(())
    });
    rt.shutdown_timeout(Duration::from_millis(500));
    if let Err(error) = outcome {
        panic!("{error}");
    }
}

/// fixed 候选的包含块裁剪（codex r16）：transform 祖先（height:0 + overflow:
/// hidden）是 fixed 滚动器的包含块——其裁剪必须命中，sweep 不得采纳被裁剪的
/// fixed 幽灵容器。
#[test]
#[ignore = "需要本机 Chrome/Edge（会拉起真实无头进程）"]
fn headless_scroll_sweep_skips_cb_clipped_fixed_containers() {
    struct KillBrowserOnDrop;
    impl Drop for KillBrowserOnDrop {
        fn drop(&mut self) {
            kill_headless_processes();
        }
    }
    let _serial = HEADLESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let outcome: Result<(), String> = rt.block_on(async {
        let _guard = KillBrowserOnDrop;
        let transport = HeadlessChromiumTransport::new(std::env::temp_dir());
        let browser = CdpBrowser::new(Arc::new(transport) as Arc<dyn DevtoolsTransport>);

        let page = "<html><body style=\"margin:0\">\
                    <div style=\"height:60vh\">首屏占位（主文档无溢出）</div>\
                    <div style=\"height:0;overflow:hidden;transform:translateZ(0)\">\
                    <div id=\"ghost\" style=\"position:fixed;height:500px;overflow-y:auto\">\
                    <div style=\"height:3000px\">fixed 幽灵滚动容器（包含块已裁剪）</div></div></div>\
                    </body></html>";
        browser.navigate_only(&data_url(page)).await?;
        browser
            .mobile_input
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let report = browser.scroll(3).await?;
        assert!(
            !report.contains("已切换内部可视滚动容器"),
            "包含块裁剪的 fixed 容器不得入选: {report}"
        );
        assert!(report.contains("仍有"), "{report}");

        browser.close().await?;
        Ok(())
    });
    rt.shutdown_timeout(Duration::from_millis(500));
    if let Err(error) = outcome {
        panic!("{error}");
    }
}

/// 歧义裁决（codex 设计评审 Fix3 / r30）：三个互不包含、面积相当的独立可滚
/// 容器并列时，sweep 不得自动选取——如实报告歧义并保持现状。
#[test]
#[ignore = "需要本机 Chrome/Edge（会拉起真实无头进程）"]
fn headless_scroll_sweep_reports_ambiguous_panes() {
    struct KillBrowserOnDrop;
    impl Drop for KillBrowserOnDrop {
        fn drop(&mut self) {
            kill_headless_processes();
        }
    }
    let _serial = HEADLESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let outcome: Result<(), String> = rt.block_on(async {
        let _guard = KillBrowserOnDrop;
        let transport = HeadlessChromiumTransport::new(std::env::temp_dir());
        let browser = CdpBrowser::new(Arc::new(transport) as Arc<dyn DevtoolsTransport>);

        let pane = |n: &str| {
            format!(
                "<div style=\"width:30%;height:300px;overflow-y:auto\">\
                 <div style=\"height:400px\">{n} 的内容（容量仅 100px）</div></div>"
            )
        };
        let page = format!(
            "<html><body style=\"margin:0;display:flex\">{}{}{}</body></html>",
            pane("甲"),
            pane("乙"),
            pane("丙")
        );
        browser.navigate_only(&data_url(&page)).await?;
        browser
            .mobile_input
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let report = browser.scroll(3).await?;
        assert!(
            report.contains("检测到多个并列的可滚动容器"),
            "三并列容器应报歧义: {report}"
        );
        assert!(
            report.contains("仍有"),
            "歧义时不自动选取、如实上报缺口: {report}"
        );

        browser.close().await?;
        Ok(())
    });
    rt.shutdown_timeout(Duration::from_millis(500));
    if let Err(error) = outcome {
        panic!("{error}");
    }
}

/// 有界 PowerShell 执行器与持有者核验协议的行为验证（R33-02/R33-03）：
/// 只在 Windows 目标编译（执行器为 Windows 专属）；每条用真实 PowerShell，
/// 收敛阶段的受影响测试里运行。
#[cfg(all(test, target_os = "windows"))]
mod powershell_executor_tests {
    use super::*;

    #[test]
    fn bounded_executor_captures_stdout() {
        let output = run_powershell_bounded("Write-Output 'hi'", Duration::from_secs(15))
            .expect("echo 执行应成功");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "hi");
    }

    #[test]
    fn bounded_executor_nonzero_exit_is_visible() {
        let output = run_powershell_bounded("exit 3", Duration::from_secs(15)).expect("执行应成功");
        assert!(!output.status.success(), "非零退出必须可见");
    }

    #[test]
    fn bounded_executor_timeout_is_bounded_and_fails_closed() {
        let started = std::time::Instant::now();
        let result = run_powershell_bounded("Start-Sleep -Seconds 30", Duration::from_secs(2));
        assert!(result.is_err(), "超时必须按 Err（未确认）处理");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "超时回收必须有界: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn verify_protocol_reports_definite_empty() {
        let dir = std::env::temp_dir().join(format!("rclaw-verify-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("临时目录应可创建");
        let (holders, covered) =
            verify_profile_holder(&dir, &[]).expect("确认无持有者应返回 Ok(空)");
        assert!(holders.is_empty());
        assert!(covered, "无相关进程时枚举应完整覆盖");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pid_alive_probes_real_processes() {
        assert!(pid_alive(std::process::id()));
        assert!(!pid_alive(0), "pid 0 不存在");
        // 2^30 远超 Windows 实际 pid 空间：确定不存在，应判死。
        assert!(!pid_alive(1 << 30), "不存在的 pid 应判死");
    }
}
