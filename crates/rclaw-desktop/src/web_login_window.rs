//! Windows 桌面：Tauri/WebView2 原生登录窗口（与 Android WebLoginActivity 同构）。
//!
//! 取代「借用用户 Edge 的独立 Chromium + CDP」：登录窗口就是应用自己的
//! WebView2 控件（独立 user data folder），不依赖本机安装 Chrome/Edge。
//!
//! 与 CDP 路径的能力对齐：
//! - 初始化脚本：`WebviewWindowBuilder::initialization_script` 等价于
//!   `Page.addScriptToEvaluateOnNewDocument`（每次新文档都执行）；
//! - JS 取值回传：外部 origin 没有 Tauri IPC（安全面天然隔离，也不该有）。
//!   这里用**导航上报**：脚本把结果编码进
//!   `https://rclaw-login-report.invalid/<token>?d=<payload>`，由
//!   `on_navigation` 拦截（返回 false，页面不跳转）并把载荷送回等待方；
//! - cookie：`WebviewWindow::cookies_for_url` → WebView2 CookieManager
//!   （HttpOnly 可见），语义与 CDP `Network.getCookies(urls)` 同口径；
//! - 关闭：窗口 close；user data folder 由关闭任务删除（与 CDP profile 一致）。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rclaw_tools::cdp_browser::CookieRecord;

/// 内部上报专用主机：`.invalid` 是保留 TLD，永不解析；导航被拦截，不出网。
const REPORT_HOST: &str = "rclaw-login-report.invalid";
/// 单次上报等待：超时即重派发同一段脚本再等。WebView2 实证 ExecuteScript
/// 可能静默不执行（不报错也不上报）；重发同 token 幂等——上报处理器按 token
/// 取走 sender，迟到的重复上报找不到条目直接忽略。
const REPORT_WAIT: Duration = Duration::from_secs(3);
/// 重派发上限：3s × 5 ≈ 15s（与原单次等待上限等量预算）。
const MAX_DISPATCH_ATTEMPTS: u32 = 5;

type Pending = Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<Result<String, String>>>>>;

/// 解析上报导航：`https://rclaw-login-report.invalid/<token>?d=<payload>`
/// （成功）或 `?e=<error>`（失败）。非上报主机返回 None。
fn parse_report(candidate: &tauri::Url) -> Option<(String, Result<String, String>)> {
    if candidate.host_str() != Some(REPORT_HOST) {
        return None;
    }
    let token = candidate.path().trim_start_matches('/').to_string();
    if token.is_empty() {
        return None;
    }
    let mut payload = Err("登录脚本结果上报缺少载荷".to_string());
    for (key, value) in candidate.query_pairs() {
        match key.as_ref() {
            "d" => payload = Ok(value.to_string()),
            "e" => payload = Err(value.to_string()),
            _ => {}
        }
    }
    Some((token, payload))
}

/// 一个原生 WebView2 登录窗口 + JS 上报通道。
pub struct WebviewLogin {
    window: tauri::WebviewWindow,
    pending: Pending,
    token_seq: AtomicU64,
    closed: AtomicBool,
}

impl WebviewLogin {
    /// 打开登录窗口（`label` 必须进程内唯一）。
    ///
    /// `init_script` 在每次新文档装载前执行（与 CDP `addScriptToEvaluateOnNewDocument`
    /// 同语义）；这里会再包一层只在本窗口主文档执行的门（外部 origin 无 IPC，
    /// 但仍避免脚本在子帧重复注入造成 fetch 包装叠加）。
    pub fn open(
        app: &tauri::AppHandle,
        label: &str,
        title: &str,
        url: &str,
        init_script: &str,
        data_dir: std::path::PathBuf,
    ) -> Result<Self, String> {
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let reports = pending.clone();
        let parsed = tauri::Url::parse(url).map_err(|error| format!("登录页 URL 无效: {error}"))?;
        let window =
            tauri::WebviewWindowBuilder::new(app, label, tauri::WebviewUrl::External(parsed))
                .title(title)
                .inner_size(560.0, 800.0)
                .data_directory(data_dir)
                .initialization_script(init_script)
                .on_navigation(move |candidate| {
                    let Some((token, payload)) = parse_report(candidate) else {
                        return candidate.host_str() != Some(REPORT_HOST);
                    };
                    if let Ok(mut map) = reports.lock() {
                        if let Some(sender) = map.remove(&token) {
                            let _ = sender.send(payload);
                        }
                    }
                    // 拦截上报导航：页面保持原样。
                    false
                })
                .build()
                .map_err(|error| format!("WebView2 登录窗口创建失败: {error}"))?;
        Ok(Self {
            window,
            pending,
            token_seq: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        })
    }

    /// 首次导航由窗口创建完成；这里只复核 URL 可解析（与 CDP 版签名兼容）。
    pub async fn navigate_login_page(&self, url: &str) -> Result<(), String> {
        tauri::Url::parse(url).map_err(|error| format!("登录页 URL 无效: {error}"))?;
        Ok(())
    }

    pub fn current_url(&self) -> Result<String, String> {
        self.window
            .url()
            .map(|url| url.to_string())
            .map_err(|error| format!("读取登录页地址失败: {error}"))
    }

    /// 执行 JS 表达式并等结果（字符串原样，其它值 `JSON.stringify`）。
    pub async fn evaluate_json(&self, expression: &str) -> Result<String, String> {
        // 与 close 的清表同锁登记（评审 r1 P2-01）：锁内复核 closed，避免
        // 「检查后置位+清表」把新登记的 sender 漏在表里空等满预算。
        let (token, mut receiver) = {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| "登录窗口状态损坏".to_string())?;
            if self.closed.load(Ordering::SeqCst) {
                return Err("登录窗口已关闭".to_string());
            }
            let seq = self.token_seq.fetch_add(1, Ordering::SeqCst);
            let token = format!("r{seq:x}{:x}", std::process::id());
            let (sender, receiver) = tokio::sync::oneshot::channel();
            map.insert(token.clone(), sender);
            (token, receiver)
        };
        let script = format!(
            "Promise.resolve().then(() => ({expression})).then(\
             v => {{ location.href = 'https://{REPORT_HOST}/{token}?d=' + encodeURIComponent(typeof v === 'string' ? v : JSON.stringify(v)); }}, \
             e => {{ location.href = 'https://{REPORT_HOST}/{token}?e=' + encodeURIComponent(String(e && e.message || e)); }});",
        );
        // 表达式必须可重复执行（纯读/幂等写）：上报静默丢失时本通道会重派发
        // 同一段脚本；登录轮询的各段表达式（文档稳定 ID、页面提取、复核读取）
        // 都满足。
        for attempt in 1..=MAX_DISPATCH_ATTEMPTS {
            // 派发前先消费已到达的结果/关闭（评审 r1 P2-01）：迟到报告与关闭
            // 不再触发多余的一次派发。
            match receiver.try_recv() {
                Ok(result) => return result,
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    return Err("登录窗口已关闭".to_string());
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
            }
            if self.closed.load(Ordering::SeqCst) {
                // 收尾（评审 r2 P2-01）：先持锁移除 token——上报端持同一把锁
                // remove+send，先取得锁则后续报告无条目可投；再在锁外补读一次
                // 已送达的回包（检查与清表之间送达的结果优先交付）。
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&token);
                }
                if let Ok(result) = receiver.try_recv() {
                    return result;
                }
                return Err("登录窗口已关闭".to_string());
            }
            if let Err(error) = self.window.eval(&script) {
                // 收尾同上：锁内移除后锁外补读，竞态送达的结果优先于派发失败。
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&token);
                }
                if let Ok(result) = receiver.try_recv() {
                    return result;
                }
                return Err(format!("登录页脚本执行失败: {error}"));
            }
            match tokio::time::timeout(REPORT_WAIT, &mut receiver).await {
                Ok(Ok(result)) => return result,
                Ok(Err(_)) => {
                    if let Ok(mut map) = self.pending.lock() {
                        map.remove(&token);
                    }
                    if let Ok(result) = receiver.try_recv() {
                        return result;
                    }
                    return Err("登录窗口已关闭".to_string());
                }
                Err(_) if attempt == MAX_DISPATCH_ATTEMPTS => {
                    // 最终超时收尾（评审 r2 P2-01）：锁内移除后锁外补读，
                    // 超时与清表之间送达的结果优先交付。
                    if let Ok(mut map) = self.pending.lock() {
                        map.remove(&token);
                    }
                    if let Ok(result) = receiver.try_recv() {
                        return result;
                    }
                    return Err("登录页脚本执行超时".to_string());
                }
                Err(_) => {} // 上报未到：重派发同一段脚本再等。
            }
        }
        unreachable!("重派发循环必然在 MAX_DISPATCH_ATTEMPTS 内返回")
    }

    /// 读取指定 URL 会实际携带的 cookie（含 HttpOnly），多 URL 去重
    /// （name+domain+path，与 CDP `Network.getCookies(urls)` 同口径）。
    pub fn cookies_for_urls(&self, urls: &[&str]) -> Result<Vec<CookieRecord>, String> {
        let mut out = Vec::new();
        let mut seen: HashSet<(String, String, String)> = HashSet::new();
        for url in urls {
            let parsed =
                tauri::Url::parse(url).map_err(|error| format!("cookie URL 无效: {error}"))?;
            let cookies = self
                .window
                .cookies_for_url(parsed)
                .map_err(|error| format!("读取登录 cookie 失败: {error}"))?;
            for cookie in cookies {
                let name = cookie.name().to_string();
                let domain = cookie.domain().unwrap_or("").to_string();
                let path = cookie.path().unwrap_or("/").to_string();
                if !seen.insert((name.clone(), domain.clone(), path.clone())) {
                    continue;
                }
                out.push(CookieRecord {
                    name,
                    value: cookie.value().to_string(),
                    domain,
                    path,
                    http_only: cookie.http_only().unwrap_or(false),
                    secure: cookie.secure().unwrap_or(false),
                    expires: cookie
                        .expires()
                        .and_then(|expiration| expiration.datetime())
                        .map(|value| value.unix_timestamp() as f64)
                        .unwrap_or(0.0),
                });
            }
        }
        Ok(out)
    }

    pub fn close(&self) -> Result<(), String> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        // 关闭先让所有等待方失败退出，避免轮询线程空等 15s。
        if let Ok(mut map) = self.pending.lock() {
            map.clear();
        }
        self.window
            .close()
            .map_err(|error| format!("关闭登录窗口失败: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_report, REPORT_HOST};

    fn url(raw: &str) -> tauri::Url {
        tauri::Url::parse(raw).expect("test url")
    }

    #[test]
    fn report_urls_route_by_token_and_payload() {
        // 成功载荷：token 从路径取，值从 `d` 取。
        let (token, payload) =
            parse_report(&url(&format!("https://{REPORT_HOST}/r7?d=hello%20world"))).unwrap();
        assert_eq!(token, "r7");
        assert_eq!(payload.unwrap(), "hello world");
        // 失败载荷：`e` 分支。
        let (token, payload) =
            parse_report(&url(&format!("https://{REPORT_HOST}/r8?e=boom"))).unwrap();
        assert_eq!(token, "r8");
        assert_eq!(payload.unwrap_err(), "boom");
        // 缺载荷：错误而不是成功。
        let (_, payload) = parse_report(&url(&format!("https://{REPORT_HOST}/r9"))).unwrap();
        assert!(payload.is_err());
        // 非上报主机 / 空 token：不拦截（普通导航放行）。
        assert!(parse_report(&url("https://chatglm.cn/")).is_none());
        assert!(parse_report(&url(&format!("https://{REPORT_HOST}/"))).is_none());
    }
}
