//! Windows 桌面：Tauri/WebView2 原生登录窗口（与 Android WebLoginActivity 同构）。
//!
//! 取代「借用用户 Edge 的独立 Chromium + CDP」：登录窗口就是应用自己的
//! WebView2 控件（独立 user data folder），不依赖本机安装 Chrome/Edge。
//!
//! 与 CDP 路径的能力对齐：
//! - 初始化脚本：`WebviewWindowBuilder::initialization_script` 等价于
//!   `Page.addScriptToEvaluateOnNewDocument`（每次新文档都执行）；
//! - JS 取值回传：外部 origin 没有 Tauri IPC（安全面天然隔离，也不该有）。
//!   用 `eval_with_callback` 原生回调交付：表达式包 try/catch 封包，
//!   `ExecuteScript` 把返回值 JSON 序列化后经回调送回等待方，**全程零导航**；
//! - cookie：`WebviewWindow::cookies_for_url` → WebView2 CookieManager
//!   （HttpOnly 可见），语义与 CDP `Network.getCookies(urls)` 同口径；
//! - 关闭：窗口 close；user data folder 由关闭任务删除（与 CDP profile 一致）。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rclaw_tools::cdp_browser::CookieRecord;

/// 单次原生回调等待：超时按同一 token 重派发同一段脚本再等；首个回调取走
/// sender，迟到的重复回调找不到条目直接忽略（ExecuteScript 可能静默不执行，
/// 重发幂等——表达式均为纯读/幂等写）。
const REPORT_WAIT: Duration = Duration::from_secs(3);
/// 重派发上限：3s × 5 ≈ 15s（与原单次等待上限等量预算）。
const MAX_DISPATCH_ATTEMPTS: u32 = 5;

type Pending = Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<Result<String, String>>>>>;

/// 解包 ExecuteScript 的 JSON 序列化结果：封包串 → 还原「裸字符串」契约。
/// 封包形状 `{"ok":true,"value":"<表达式返回的字符串>"}` / `{"ok":false,"error":"…"}`。
fn parse_eval_raw(raw: &str) -> Result<String, String> {
    let outer: serde_json::Value =
        serde_json::from_str(raw).map_err(|error| format!("登录页脚本结果解析失败: {error}"))?;
    let envelope = match &outer {
        // 字符串返回值被 JSON 引号包裹：先解一层。
        serde_json::Value::String(envelope) => serde_json::from_str::<serde_json::Value>(envelope)
            .map_err(|error| format!("登录页脚本封包解析失败: {error}"))?,
        other => other.clone(),
    };
    let ok = envelope
        .get("ok")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if !ok {
        let error = envelope
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("未知错误");
        return Err(format!("登录页脚本执行失败: {error}"));
    }
    envelope
        .get("value")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "登录页脚本结果缺少 value".to_string())
}

/// 一个原生 WebView2 登录窗口 + JS 取值通道。
pub struct WebviewLogin {
    window: tauri::WebviewWindow,
    pending: Pending,
    token_seq: AtomicU64,
    closed: AtomicBool,
    /// 窗口已被销毁（用户标题栏 ×/Alt+F4）：close() 对已销毁窗口幂等跳过，
    /// profile 清理由关闭任务完成（评审 slot-r1 P1）。
    destroyed: Arc<AtomicBool>,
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
        let parsed = tauri::Url::parse(url).map_err(|error| format!("登录页 URL 无效: {error}"))?;
        let window =
            tauri::WebviewWindowBuilder::new(app, label, tauri::WebviewUrl::External(parsed))
                .title(title)
                .inner_size(560.0, 800.0)
                // 先隐藏建窗：销毁监听注册完成后再 show（否则监听安装前的
                // ×/Alt+F4 会丢销毁事件 → 会话不收尾 → 槽位卡死，slot-r2 P1）。
                .visible(false)
                .data_directory(data_dir)
                .initialization_script(init_script)
                .build()
                .map_err(|error| format!("WebView2 登录窗口创建失败: {error}"))?;
        Ok(Self {
            window,
            pending,
            token_seq: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            destroyed: Arc::new(AtomicBool::new(false)),
        })
    }

    /// 注册销毁收尾（用户手动关窗）：置 destroyed 标志、清空 pending（唤醒
    /// 在途 oneshot——评审 slot-r2 P2）并回调宿主（宿主用它异步 retire 登录
    /// 会话——判死回收只在 Android 编译，桌面必须靠这个钩子，否则手动关窗
    /// 后槽位永久卡住，评审 slot-r1 P1）。
    pub fn on_destroyed(&self, callback: impl Fn() + Send + 'static) {
        let flag = self.destroyed.clone();
        let pending = self.pending.clone();
        self.window.on_window_event(move |event| {
            if matches!(event, tauri::WindowEvent::Destroyed) {
                flag.store(true, Ordering::SeqCst);
                if let Ok(mut map) = pending.lock() {
                    map.clear();
                }
                callback();
            }
        });
    }

    /// 显示窗口（建窗时 hidden，销毁监听就绪后由启动任务调用）。
    pub fn show(&self) -> Result<(), String> {
        self.window
            .show()
            .map_err(|error| format!("显示登录窗口失败: {error}"))
    }

    /// 首次导航由窗口创建完成；这里只复核 URL 可解析（与 CDP 版签名兼容）。
    pub async fn navigate_login_page(&self, url: &str) -> Result<(), String> {
        tauri::Url::parse(url).map_err(|error| format!("登录页 URL 无效: {error}"))?;
        Ok(())
    }

    /// 会话中途的真实主帧导航（回站 reload 用，2026-12-09 mimo）：走
    /// `WebviewWindow::navigate`（tauri 2.11+ 原生导航，不用 eval 注入的
    /// location 赋值——评审 ws-r1 P1-01 已确认该通道与厂商导航竞争）。
    pub fn navigate_reload(&self, url: &str) -> Result<(), String> {
        let parsed = tauri::Url::parse(url).map_err(|error| format!("回站 URL 无效: {error}"))?;
        self.window
            .navigate(parsed)
            .map_err(|error| format!("回站导航失败: {error}"))
    }

    pub fn current_url(&self) -> Result<String, String> {
        self.window
            .url()
            .map(|url| url.to_string())
            .map_err(|error| format!("读取登录页地址失败: {error}"))
    }

    /// 执行 JS 表达式并等结果（返回表达式的字符串结果；v2.8.56 起经
    /// `eval_with_callback` 原生回调交付，**全程无导航**）。
    ///
    /// 历史：v2.8.54/55 用 `location.href` 导航上报——页内定时器在宿主清理
    /// token 后仍可能发出迟到的顶层导航赋值（评审 ws-r1 P1-01 模拟到 31s），
    /// 可能与厂商自身导航竞争；整个通道已删除（用户现场白屏根因仍待确认）。
    pub async fn evaluate_json(&self, expression: &str) -> Result<String, String> {
        // 与 close 的清表同锁登记：锁内复核 closed，避免「检查后置位+清表」
        // 把新登记的 sender 漏在表里空等满预算。
        let (token, mut receiver) = {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| "登录窗口状态损坏".to_string())?;
            if self.closed.load(Ordering::SeqCst) || self.destroyed.load(Ordering::SeqCst) {
                return Err("登录窗口已关闭".to_string());
            }
            let seq = self.token_seq.fetch_add(1, Ordering::SeqCst);
            let token = format!("r{seq:x}{:x}", std::process::id());
            let (sender, receiver) = tokio::sync::oneshot::channel();
            map.insert(token.clone(), sender);
            (token, receiver)
        };
        // 结果封包：try/catch 包住表达式（WebView2 ExecuteScript 不透传异常，
        // tauri 文档明载 Windows 限制）。ExecuteScript 把返回值 JSON 序列化后
        // 经原生回调交付；成功 value / 失败 error 都走同一封包。
        let script = format!(
            "(() => {{ try {{ return JSON.stringify({{ ok: true, value: ({expression}) }}); }} catch (e) {{ return JSON.stringify({{ ok: false, error: String(e && e.message || e) }}); }} }})()"
        );
        // 表达式必须可重复执行（纯读/幂等写）：回调静默丢失时本通道会重派发
        // 同一段脚本；登录轮询的各段表达式（文档稳定 ID、页面提取、复核读取）
        // 都满足。
        for attempt in 1..=MAX_DISPATCH_ATTEMPTS {
            // 派发前先消费已到达的结果/关闭：迟到回包与关闭不再触发多余的
            // 一次派发。
            match receiver.try_recv() {
                Ok(result) => return result.and_then(|raw| parse_eval_raw(&raw)),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    return Err("登录窗口已关闭".to_string());
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
            }
            if self.closed.load(Ordering::SeqCst) {
                // 收尾：先持锁移除 token——回调端持同一把锁 remove+send，先
                // 取得锁则后续回调无条目可投；再在锁外补读一次已送达的回包。
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&token);
                }
                if let Ok(result) = receiver.try_recv() {
                    return result.and_then(|raw| parse_eval_raw(&raw));
                }
                return Err("登录窗口已关闭".to_string());
            }
            let reports = self.pending.clone();
            let token_cb = token.clone();
            let dispatched = self.window.eval_with_callback(script.clone(), move |raw| {
                // 原生回调（UI 线程）：取走 sender 并投递，先到先得；迟到/
                // 重复回调找不到条目直接忽略。raw 是 ExecuteScript 的 JSON
                // 序列化结果，封包解析收口在 parse_eval_raw。
                if let Ok(mut map) = reports.lock() {
                    if let Some(sender) = map.remove(&token_cb) {
                        let _ = sender.send(Ok(raw));
                    }
                }
            });
            if let Err(error) = dispatched {
                // 收尾同上：锁内移除后锁外补读，竞态送达的结果优先于派发失败。
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&token);
                }
                if let Ok(result) = receiver.try_recv() {
                    return result.and_then(|raw| parse_eval_raw(&raw));
                }
                return Err(format!("登录页脚本执行失败: {error}"));
            }
            match tokio::time::timeout(REPORT_WAIT, &mut receiver).await {
                Ok(Ok(result)) => return result.and_then(|raw| parse_eval_raw(&raw)),
                Ok(Err(_)) => {
                    if let Ok(mut map) = self.pending.lock() {
                        map.remove(&token);
                    }
                    if let Ok(result) = receiver.try_recv() {
                        return result.and_then(|raw| parse_eval_raw(&raw));
                    }
                    return Err("登录窗口已关闭".to_string());
                }
                Err(_) if attempt == MAX_DISPATCH_ATTEMPTS => {
                    // 最终超时收尾：锁内移除后锁外补读，超时与清表之间送达的
                    // 结果优先交付。
                    if let Ok(mut map) = self.pending.lock() {
                        map.remove(&token);
                    }
                    if let Ok(result) = receiver.try_recv() {
                        return result.and_then(|raw| parse_eval_raw(&raw));
                    }
                    return Err("登录页脚本执行超时".to_string());
                }
                Err(_) => {} // 回包未到：重派发同一段脚本再等。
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
        if self.destroyed.load(Ordering::SeqCst) {
            // 窗口已销毁（用户手动关窗）：跳过 close（对已销毁窗口会报错），
            // profile 清理交给关闭任务。
            return Ok(());
        }
        self.window
            .close()
            .map_err(|error| format!("关闭登录窗口失败: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::parse_eval_raw;

    #[test]
    fn parse_eval_raw_unwraps_execute_script_json() {
        // ExecuteScript 把返回的封包字符串再做一次 JSON 编码：
        // 用 serde_json::to_string 复刻这一层，避免手写易错的转义字面量。
        let envelope = r#"{"ok":true,"value":"{\"user_id\":\"u\"}"}"#;
        let raw = serde_json::to_string(envelope).unwrap();
        let value = parse_eval_raw(&raw).unwrap();
        assert_eq!(value, r#"{"user_id":"u"}"#);

        let err_envelope = r#"{"ok":false,"error":"boom"}"#;
        let raw = serde_json::to_string(err_envelope).unwrap();
        assert!(parse_eval_raw(&raw).unwrap_err().contains("boom"));

        let missing = r#"{"ok":true}"#;
        let raw = serde_json::to_string(missing).unwrap();
        assert!(parse_eval_raw(&raw).is_err());
    }
}
