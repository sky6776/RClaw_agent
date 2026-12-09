//! 免费网页模型的运行时服务（设计稿 §15.1 / §18.1 / §19.1 / §21.2–§21.3 / §23–§24）。
//!
//! 职责：
//! - 凭据生命周期：平台存储 + 进程内缓存 + **代际（generation）** + 进行中请求计数；
//! - 目录：live 快照（按账号指纹隔离）持久化到 state.sqlite kv，失败回落内置清单；
//! - 提供 `WebProvider`（每次发送冻结模型/档位/搜索/凭据代际）；
//! - Z.ai 验证码：挂起原发送，等待验证窗口回调（首个终态生效）。
//!
//! 锁序约定：**vendor 锁 → chat 锁**。这里只持 vendor 锁，不回调上层。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use rclaw_llm::web::catalog::{
    account_fingerprint, canonical_id, parse_canonical, CatalogRegistry, CatalogSource,
    CATALOG_MAX_AGE_SECS,
};
use rclaw_llm::web::credential::{CredentialPersistence, WebCredentialStore};
use rclaw_llm::web::{vendors, WebCredential, WebErrorKind, WebModel, WebProvider, WebVendor};
use rclaw_llm::{LlmError, Result};
use tokio::sync::oneshot;

/// 登录态（与模型资格分离）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginState {
    Ready,
    NeedsLogin,
}

/// 到期前主动续期的提前量（秒，2026-12-09）：z.ai 的续期端点按请求方 token
/// 自身的过期时间校验，过期后再续期必然 401——必须在窗口内续期。窗口取
/// 10 分钟：足够覆盖一次长回答的派发，又不至于频繁打扰（每凭据生命周期
/// 至多触发一轮）。
const REFRESH_EARLY_SECS: i64 = 10 * 60;

impl LoginState {
    pub fn as_str(self) -> &'static str {
        match self {
            LoginState::Ready => "ready",
            LoginState::NeedsLogin => "needs_login",
        }
    }
}

/// 运行时事件（宿主转成 Tauri 事件）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WebEvent {
    CaptchaRequired {
        prompt_id: String,
        vendor: String,
        send_id: String,
    },
    CaptchaFinished {
        prompt_id: String,
        outcome: String,
    },
    CatalogUpdated {
        vendor: String,
    },
    CredentialChanged {
        vendor: String,
        generation: u64,
    },
}

/// 明确登录失效的通知（带会话与发送身份，前端据此只恢复对应会话的草稿）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct LoginNeeded {
    pub vendor: String,
    pub chat_id: String,
    pub send_id: String,
}

/// 已发布凭据的只读快照（发布/清除时整体替换，读侧不取厂商锁）。
#[derive(Debug, Clone)]
pub struct CachedAccount {
    pub fingerprint: String,
    pub expires_at: Option<i64>,
    /// app 手机验证码凭据（方案 B）：普通会话按此与 refresh 有无做账号/游客分流。
    pub is_phone_login: bool,
    pub has_refresh: bool,
}

pub type WebEventSink = Arc<dyn Fn(WebEvent) + Send + Sync>;

/// 完整正文摘要：role + 按顺序的全部内容块（文本字节 / 附件 path+sha256）。
///
/// 与 [`attachments_digest`] 不同，它覆盖**整条消息**（含正文文本），是重启重投时
/// 证明「这条消息行仍是提交时的那一份」的依据；输入为空也产出非空摘要，因此
/// 「旧票未记录（None）」与「空内容」不会混淆（A02）。
/// 确定性编码（R18-06）：每段先写字节长度再写内容——无长度分隔会让
/// 「A|BC」与「AB|C」同哈希；附件带 path/name/mime/size/sha256 全量元数据。
pub fn content_digest(message: &rclaw_core::Message) -> String {
    use sha2::{Digest, Sha256};
    fn put(hasher: &mut Sha256, part: &[u8]) {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    let mut hasher = Sha256::new();
    put(&mut hasher, format!("{:?}", message.role).as_bytes());
    for block in &message.content {
        match block {
            rclaw_core::ContentBlock::Text { text } => {
                hasher.update(b"T");
                put(&mut hasher, text.as_bytes());
            }
            rclaw_core::ContentBlock::Reasoning {
                reasoning_content: text,
            } => {
                hasher.update(b"R");
                put(&mut hasher, text.as_bytes());
            }
            rclaw_core::ContentBlock::AttachmentRef {
                path,
                name,
                mime,
                size,
                sha256,
                ..
            } => {
                hasher.update(b"A");
                put(&mut hasher, path.as_bytes());
                put(&mut hasher, name.as_bytes());
                put(&mut hasher, mime.as_bytes());
                put(&mut hasher, size.to_le_bytes().as_slice());
                put(&mut hasher, sha256.as_bytes());
            }
            _ => {
                // 其余块类型只计类型标记（当前枚举只有文本/推理/附件引用）。
                hasher.update(b"?");
            }
        }
    }
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 凭据**发布身份**：对凭据全部字段（键排序）+ 到期元数据做确定性哈希。
///
/// 同一份持久化凭据（同字段、同 updated_at/expires_at）跨进程重启哈希不变；
/// 任何一次轮换/换号/重登都会产生新值。发送票据签发时冻结它，重启重投时与
/// 当前凭据比对：不匹配说明凭据在崩溃后变过，旧票不得重投（A02）。
pub fn credential_publish_id(
    vendor: rclaw_llm::web::WebVendor,
    credential: &rclaw_llm::WebCredential,
) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(vendor.id().as_bytes());
    hasher.update(b"|");
    for (key, value) in &credential.fields {
        hasher.update(key.as_bytes());
        hasher.update(b"=");
        hasher.update(value.as_bytes());
        hasher.update(b";");
    }
    hasher.update(format!("exp={:?}", credential.expires_at).as_bytes());
    hasher.update(format!("upd={}", credential.updated_at).as_bytes());
    let digest = hasher.finalize();
    digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 普通会话的清言聊天身份作用域（方案 B）：仅桌面 UI 通道（`desktop`）的
/// Glm 走游客/账号分流；其余通道与厂商一律保持账号语义。
pub fn chat_scope(vendor: WebVendor, channel: &str) -> bool {
    vendor == WebVendor::Glm && channel == "desktop"
}
/// 版本化的有序附件媒体描述（§8.19，R15/R16/R17）：**外发字段** name/MIME/size/SHA
/// 与顺序，信封 `{"v":2,"items":[...]}`。路径不参与（源路径 vs 暂存副本路径必然
/// 不同；副本身份另由持久附件摘要见证）。签票、预览/确认、提交、重投必须用同一
/// 口径；没有 `v` 的旧票形状一律不认（R17 P1-03）。
pub fn media_signature(refs: &[rclaw_core::ContentBlock]) -> String {
    let items: Vec<serde_json::Value> = refs
        .iter()
        .filter_map(|block| match block {
            rclaw_core::ContentBlock::AttachmentRef {
                name,
                mime,
                size,
                sha256,
                ..
            } => Some(serde_json::json!({
                "name": name,
                "mime": mime,
                "size": size,
                "sha256": sha256,
            })),
            _ => None,
        })
        .collect();
    if items.is_empty() {
        return String::new();
    }
    media_signature_envelope(items)
}

/// 媒体描述信封（v2）。所有产出点都必须经过它，避免「一半 v2 一半裸数组」。
pub fn media_signature_envelope(items: Vec<serde_json::Value>) -> String {
    serde_json::json!({ "v": 2, "items": items }).to_string()
}

/// 完整版本化媒体描述的稳定摘要（R19 P1-04）：预览/确认用它把同一张票的
/// name/MIME/size/SHA 全字段绑进授权，而不只绑有序 SHA 列表。
pub fn media_description_digest(signature: &str) -> String {
    if signature.is_empty() {
        return String::new();
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(signature.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 解析 v2 媒体描述里的**有序 SHA 列表**；空串 = 无附件（返回空列表），
/// 旧格式/损坏 = None（调用方按不一致拒绝）。
pub fn media_signature_hashes(signature: &str) -> Option<Vec<String>> {
    if signature.is_empty() {
        return Some(Vec::new());
    }
    let value: serde_json::Value = serde_json::from_str(signature).ok()?;
    if value.get("v").and_then(|value| value.as_i64()) != Some(2) {
        return None;
    }
    let items = value.get("items")?.as_array()?;
    items
        .iter()
        .map(|item| item.get("sha256")?.as_str().map(str::to_string))
        .collect()
}

/// 兼容别名（旧调用点）。
pub fn media_description(refs: &[rclaw_core::ContentBlock]) -> String {
    media_signature(refs)
}

/// 附件身份的稳定摘要（§8.12/§8.19）：按顺序取 `(path, sha256, name, mime, size)`，
/// 空列表返回空串（表示「无附件」）。输出带 `v2:` 前缀（R17 P1-03）：旧版本冻结的
/// 十六进制摘要永远不匹配，缺新版见证的非空附件票会按会话拒绝并要求重新确认。
pub fn attachments_digest(refs: &[rclaw_core::ContentBlock]) -> String {
    use sha2::{Digest, Sha256};
    let mut parts = Vec::new();
    for block in refs {
        if let rclaw_core::ContentBlock::AttachmentRef {
            path,
            name,
            mime,
            size,
            sha256,
            ..
        } = block
        {
            parts.push(format!(
                "{path}\u{1f}{sha256}\u{1f}{name}\u{1f}{mime}\u{1f}{size}"
            ));
        }
    }
    if parts.is_empty() {
        return String::new();
    }
    let digest = Sha256::digest(parts.join("\n").as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("v2:{hex}")
}

struct VendorState {
    credential: Option<WebCredential>,
    generation: u64,
    /// 清除/轮换屏障：为真时拒绝新准入。
    barrier: bool,
    /// 已准入未结束的请求数。
    active: usize,
    /// 当前代际的取消信号：保存/清除时 cancel 旧代际，在途请求据此中止。
    epoch: Arc<tokio_util::sync::CancellationToken>,
    /// 目录刷新序号：与代际同一把锁推进/校验，旧请求不能覆盖新结果。
    catalog_seq: u64,
}

struct VendorSlot {
    state: Mutex<VendorState>,
}

impl VendorSlot {
    fn new(credential: Option<WebCredential>) -> Self {
        VendorSlot {
            state: Mutex::new(VendorState {
                credential,
                generation: 1,
                barrier: false,
                active: 0,
                epoch: Arc::new(tokio_util::sync::CancellationToken::new()),
                catalog_seq: 0,
            }),
        }
    }
}

/// 屏障守卫：持有者被丢弃（调用方 future 被取消）时释放自己置位的屏障。
///
/// 保存/清除都是「先置屏障 → 等 active==0 → 落盘 → 发布」。等待阶段是 await 点，
/// IPC future 被丢弃会让屏障永远置位，后续登录都会看到「登录态正在变更」。
struct BarrierReleaser {
    slot: Arc<VendorSlot>,
    generation: u64,
    armed: bool,
}

impl BarrierReleaser {
    fn new(slot: Arc<VendorSlot>, generation: u64) -> Self {
        BarrierReleaser {
            slot,
            generation,
            armed: true,
        }
    }

    /// 正常收尾（已自行复位屏障）后调用，Drop 不再干预。
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for BarrierReleaser {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut guard) = self.slot.state.lock() {
            if guard.generation == self.generation && guard.barrier {
                guard.barrier = false;
            }
        }
    }
}

/// 厂商闸门下冻结的「已发布凭据」快照。
pub struct PublishedCredential {
    pub credential: WebCredential,
    pub generation: u64,
    pub fingerprint: String,
}

/// 一个已准入的副作用额度；`Drop` 递减 active。
pub struct CredentialLease {
    slot: Arc<VendorSlot>,
    vendor: WebVendor,
    generation: u64,
    /// 准入时冻结的账号指纹：续期/回执只认同一稳定身份。
    fingerprint: String,
    epoch: Arc<tokio_util::sync::CancellationToken>,
    /// 已提前释放 in-flight 名额（不重复递减，lease 本身仍可做代际判定）。
    released: AtomicBool,
}

impl CredentialLease {
    /// 未撤销且代际未变。
    pub fn check(&self) -> bool {
        let guard = match self.slot.state.lock() {
            Ok(guard) => guard,
            Err(_) => return false,
        };
        if guard.barrier || guard.generation != self.generation {
            return false;
        }
        guard.credential.is_some()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 准入时冻结的账号指纹（可能为空：该凭据无稳定身份字段）。
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// 代际取消信号：保存/清除/轮换后触发，在途请求必须中止并丢弃结果。
    pub fn cancellation(&self) -> tokio_util::sync::CancellationToken {
        (*self.epoch).clone()
    }

    pub fn vendor(&self) -> WebVendor {
        self.vendor
    }
}

impl CredentialLease {
    /// 提前释放 in-flight 名额：续期/换号要等 active==0，而本请求自己正持有名额。
    /// 释放后 lease 仍可用于代际校验（`check`/`generation`），Drop 不再重复递减。
    pub fn release_active(&self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Ok(mut guard) = self.slot.state.lock() {
            guard.active = guard.active.saturating_sub(1);
        }
    }
}

impl Drop for CredentialLease {
    fn drop(&mut self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Ok(mut guard) = self.slot.state.lock() {
            guard.active = guard.active.saturating_sub(1);
        }
    }
}

/// 验证码等待结果（只会有一个终态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptchaResolution {
    Completed(String),
    Cancelled,
    TimedOut,
    /// 完成回调到达但已失效（token 过期/账号变更/代际变更）。
    Failed,
}

struct CaptchaPrompt {
    #[allow(dead_code)]
    prompt_id: String,
    #[allow(dead_code)]
    send_id: String,
    vendor: WebVendor,
    fingerprint: String,
    generation: u64,
    created_at: i64,
    /// 宿主窗口资格：同一 prompt 只允许开一次窗（终态随 prompt 移除）。
    window_opened: bool,
    resolver: oneshot::Sender<CaptchaResolution>,
}

/// 阿里云验证码 token TTL ≈ 4 分钟；完成回调超过该窗口即视为失效。
const CAPTCHA_TTL_SECS: i64 = 240;

/// 网页模型运行时服务。
pub struct WebModels {
    store: Arc<dyn WebCredentialStore>,
    slots: HashMap<WebVendor, Arc<VendorSlot>>,
    catalogs: RwLock<CatalogRegistry>,
    /// 每个厂商当前已发布凭据的账号指纹与过期时间缓存。
    ///
    /// 目录解析、登录态查询都不再取厂商锁，避免「会话变更锁 → 厂商锁」与
    /// 「厂商锁 → 会话变更锁」形成锁环（B1）。
    fingerprints: RwLock<HashMap<WebVendor, CachedAccount>>,
    session: Mutex<Option<rclaw_store::SessionStore>>,
    events: Mutex<Option<WebEventSink>>,
    captcha: Mutex<HashMap<String, CaptchaPrompt>>,
    /// 已终结且当时窗口已开启的 prompt：拒绝迟到的开窗，供宿主主动关闭。
    captcha_terminated: Mutex<std::collections::VecDeque<String>>,
    next_prompt: AtomicU64,
    /// 明确登录失效的通知（厂商 + 会话 + 发送身份）：前端据此提示重新登录。
    login_needed: Mutex<Vec<LoginNeeded>>,
    /// 每厂商续期 singleflight（异步锁，持有跨 await，不得在厂商同步锁内取）：
    /// 并发到期只放一个真正发起续期，其余等待后重查。没有它，两个并发续期会
    /// 先后拿同一旧 refresh token 打上游——轮换型端点上第二个 401 会被
    /// ensure_ready 按「明确失效」清掉首个刚发布的新凭据（2026-12-09 kimi
    /// 一轮对比后全局掉登录的候选根因）。
    refresh_gates: Mutex<HashMap<WebVendor, Arc<tokio::sync::Mutex<()>>>>,
}

impl WebModels {
    pub fn new(store: Arc<dyn WebCredentialStore>) -> Self {
        let mut slots = HashMap::new();
        for vendor in WebVendor::ALL {
            let credential = match store.load(vendor) {
                Ok(credential) => credential,
                Err(error) => {
                    tracing::warn!(vendor = vendor.id(), %error, "读取网页模型凭据失败，按未登录处理");
                    None
                }
            };
            slots.insert(vendor, Arc::new(VendorSlot::new(credential)));
        }
        let mut fingerprints = HashMap::new();
        for vendor in WebVendor::ALL {
            if let Some(credential) = slots
                .get(&vendor)
                .and_then(|slot| slot.state.lock().ok())
                .and_then(|guard| guard.credential.clone())
            {
                // 空指纹也保留（R16-05）：「凭据已发布、身份未知」与「未登录」是
                // 两个状态——登录态按 Ready 展示，身份门禁照常拒绝。
                let fingerprint = account_fingerprint(vendor, &credential);
                fingerprints.insert(
                    vendor,
                    CachedAccount {
                        fingerprint,
                        expires_at: credential.expires_at,
                        is_phone_login: vendor == WebVendor::Glm
                            && rclaw_llm::web::vendors::glm::is_phone_credential(&credential),
                        has_refresh: credential.get("refresh_token").is_some(),
                    },
                );
            }
        }
        WebModels {
            store,
            slots,
            catalogs: RwLock::new(CatalogRegistry::new()),
            fingerprints: RwLock::new(fingerprints),
            session: Mutex::new(None),
            events: Mutex::new(None),
            captcha: Mutex::new(HashMap::new()),
            captcha_terminated: Mutex::new(std::collections::VecDeque::new()),
            next_prompt: AtomicU64::new(1),
            login_needed: Mutex::new(Vec::new()),
            refresh_gates: Mutex::new(HashMap::new()),
        }
    }

    /// 取（或建）指定厂商的续期闸门。厂商集合固定且无并发注册竞争，
    /// get_or_insert_with 足够。
    fn refresh_gate(&self, vendor: WebVendor) -> Arc<tokio::sync::Mutex<()>> {
        self.refresh_gates
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(vendor)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// 注入会话存储（目录快照持久化）。
    pub fn with_session_store(self, session: rclaw_store::SessionStore) -> Self {
        let mut models = self;
        models.load_saved_catalogs(&session);
        if let Ok(mut slot) = models.session.lock() {
            *slot = Some(session);
        }
        models
    }

    pub fn with_event_sink(self, sink: WebEventSink) -> Self {
        if let Ok(mut slot) = self.events.lock() {
            *slot = Some(sink);
        }
        self
    }

    /// 运行期注入事件转发器（宿主装配完成后调用）。`with_event_sink` 是构建期
    /// 形式，而 WebModels 在 rclaw-cli bootstrap 内构造、宿主（桌面/APK）拿不到
    /// 构建过程——r1-P2：目录更新/凭据变化此前从未到达前端，登录后的目录
    /// 刷新要等重聚焦才可见。
    pub fn install_event_sink(&self, sink: WebEventSink) {
        if let Ok(mut slot) = self.events.lock() {
            *slot = Some(sink);
        }
    }

    fn emit(&self, event: WebEvent) {
        if let Ok(slot) = self.events.lock() {
            if let Some(sink) = slot.as_ref() {
                sink(event);
            }
        }
    }

    fn load_saved_catalogs(&mut self, session: &rclaw_store::SessionStore) {
        let mut registry = CatalogRegistry::new();
        for vendor in WebVendor::ALL {
            // 普通会话目录键（r1-P1-1）：Glm 手机凭据→账号键，其余（含无凭据
            // 的游客）→ 固定 glm-guest 键；其余厂商账号键照旧。
            let fingerprint = if vendor == WebVendor::Glm {
                self.chat_catalog_key(vendor).unwrap_or_default()
            } else {
                self.credential(vendor)
                    .map(|credential| account_fingerprint(vendor, &credential))
                    .unwrap_or_default()
            };
            if fingerprint.is_empty() {
                continue;
            }
            let key = catalog_key(vendor, &fingerprint);
            let Ok(Some(value)) = session.journal().kv_get(&key) else {
                continue;
            };
            match serde_json::from_value::<rclaw_llm::web::catalog::WebCatalogSnapshot>(value) {
                Ok(mut snapshot) => {
                    // 身份先核对再重盖（r3 评审 P2-1）：正文 vendor/账号指纹与
                    // KV 键不一致的错置快照（跨厂商/跨账号串写）一律忽略，
                    // 沿用内置清单，防止错置行被盖上当前厂商身份后混入。
                    if snapshot.vendor != vendor.id() || snapshot.account_fingerprint != fingerprint
                    {
                        tracing::warn!(
                            vendor = vendor.id(),
                            "目录快照身份与 KV 键不符，忽略并使用内置清单"
                        );
                        continue;
                    }
                    // canonical 重算（不信任历史数据）。厂商级 context_length
                    // 统一重盖已删（2026-12-05）：MiniMax 目录逐模型解析
                    // context_limit（M4=400000/M3.1-Flash=512000），统一重盖会
                    // 盖错；该厂商 live 快照此前从未成功发布，无旧值需要矫正。
                    for model in &mut snapshot.models {
                        model.canonical = canonical_id(vendor, &model.vendor_model);
                    }
                    // 存量快照去重（2026-12-05 真机缺陷）：重复收集的目录（MiMo
                    // config 两个模型列表同 ID 跨块重复）已带重复行落盘，载入时
                    // 按 canonical 首现保留，否则选择器双选中直到下次刷新。
                    {
                        let mut seen = std::collections::BTreeSet::new();
                        snapshot
                            .models
                            .retain(|model| seen.insert(model.canonical.clone()));
                    }
                    // MiMo 思考档位重盖（2026-12-05 对审定案）：enableThinking:false
                    // 被服务端忽略（三变体实测照样返回思考帧），模型强制开思考
                    // ——旧快照发布的 off/low/high 是假承诺，载入时清空；新
                    // 刷新本就发布空档位。
                    if vendor == WebVendor::Mimo {
                        for model in &mut snapshot.models {
                            model.thinking_levels.clear();
                            model.default_thinking = None;
                        }
                    }
                    // Kimi 同款重盖（2026-12-06 用户指令「kimi 也是默认思考，
                    // 隐藏它的思考设置按钮」）：旧快照发布的档位是假承诺，
                    // 载入时清空；新刷新本就发布空档位。
                    if vendor == WebVendor::Kimi {
                        for model in &mut snapshot.models {
                            model.thinking_levels.clear();
                            model.default_thinking = None;
                        }
                    }
                    registry.insert(snapshot)
                }
                Err(error) => {
                    tracing::warn!(vendor = vendor.id(), %error, "目录快照解析失败，使用内置清单");
                }
            }
        }
        if let Ok(mut slot) = self.catalogs.write() {
            *slot = registry;
        }
    }

    pub fn persistence(&self, vendor: WebVendor) -> CredentialPersistence {
        self.store.status(vendor)
    }

    pub fn credential(&self, vendor: WebVendor) -> Option<WebCredential> {
        self.slots
            .get(&vendor)
            .and_then(|slot| slot.state.lock().ok())
            .and_then(|guard| guard.credential.clone())
    }

    /// 一次锁内取 `(凭据, 代际)`：provider 构造与刷新 CAS 都不允许跨两次读取。
    pub fn credential_snapshot(&self, vendor: WebVendor) -> Option<(WebCredential, u64)> {
        let slot = self.slots.get(&vendor)?;
        let guard = slot.state.lock().ok()?;
        guard
            .credential
            .clone()
            .map(|credential| (credential, guard.generation))
    }

    /// 指定代际的凭据快照（用于把挂起请求绑定到被拦截的时代）。
    pub fn credential_at_generation(
        &self,
        vendor: WebVendor,
        generation: u64,
    ) -> Option<WebCredential> {
        let slot = self.slots.get(&vendor)?;
        let guard = slot.state.lock().ok()?;
        (guard.generation == generation)
            .then(|| guard.credential.clone())
            .flatten()
    }

    /// 厂商闸门：只在「已发布凭据且未处于轮换/清除屏障」时执行 `f`，并把同一把
    /// 厂商锁下的 `(凭据, 代际, 账号指纹)` 快照交给闭包（§17.1 / §18.1 / §19.1）。
    ///
    /// 锁序：闭包持有厂商锁期间只允许再做 `会话变更锁 → SQLite`。闭包内**不得**
    /// 调用会重新取厂商锁的入口（`session_route` / `resolve` / `credential*`），
    /// 需要目录请用 [`Self::resolve_at_fingerprint`]。
    /// 返回 `None` 表示当前没有可用凭据或正处于屏障期，调用方必须拒绝本次操作。
    pub fn with_credential_gate<F, T>(&self, vendor: WebVendor, f: F) -> Option<T>
    where
        F: FnOnce(&PublishedCredential) -> T,
    {
        let slot = self.slots.get(&vendor)?;
        let guard = slot.state.lock().ok()?;
        if guard.barrier {
            return None;
        }
        let credential = guard.credential.clone()?;
        let snapshot = PublishedCredential {
            fingerprint: account_fingerprint(vendor, &credential),
            generation: guard.generation,
            credential,
        };
        Some(f(&snapshot))
    }

    /// 普通会话清言的发送身份（同一把厂商锁内计算，r1-P0-2/3/7）：
    /// - 手机凭据且（有效 或 已知过期但持有 refresh）→ 账号身份；
    /// - 其余（无凭据/旧 web 凭据/过期且缺 refresh）→ 游客身份
    ///   `glm-guest:<publish_id 前16>`（空凭据 publish_id 哈希固定 → 跨进程、
    ///   跨安装一致；同值只能证明游客类别，不见证原游客 token/设备——待
    ///   发送票拒绝跨进程重投是刻意的保守口径，r2-P2）。
    ///
    /// 手机凭据已知过期但持有 refresh 的快照仍是账号身份：轮首 ensure_ready
    /// 先续期（r1-P0-4），到签票/租约时凭据已刷新。
    fn chat_identity_locked(
        vendor: WebVendor,
        credential: Option<WebCredential>,
    ) -> (WebCredential, String) {
        debug_assert_eq!(vendor, WebVendor::Glm);
        if let Some(credential) =
            credential.filter(|credential| Self::phone_credential_usable(vendor, Some(credential)))
        {
            let fingerprint = account_fingerprint(vendor, &credential);
            return (credential, fingerprint);
        }
        let guest = rclaw_llm::WebCredential::new(vendor, Default::default());
        let id = credential_publish_id(vendor, &guest);
        let fingerprint = format!("glm-guest:{}", &id[..16.min(id.len())]);
        (guest, fingerprint)
    }

    /// Glm「可用 app 手机号账号凭据」判据（按凭据本体判定，锁内/锁外通用）：
    /// 手机凭据且（未过期 或 持有 refresh）。聊天身份分流
    ///（[`Self::chat_identity_locked`]）与目录写侧（[`Self::refresh_catalog`]）
    /// 共用（r2-P1-a：写侧传输凭据与落盘键必须同锁同判据选定）。
    fn phone_credential_usable(vendor: WebVendor, credential: Option<&WebCredential>) -> bool {
        vendor == WebVendor::Glm
            && credential.is_some_and(|credential| {
                rclaw_llm::web::vendors::glm::is_phone_credential(credential)
                    && (!credential.expired(now_secs())
                        || credential.get("refresh_token").is_some())
            })
    }

    /// 目录刷新材料（r2-P1-a）：给定厂商与槽内凭据，在同锁内选定传输凭据
    /// 与落盘键两个产物。与读侧 [`Self::chat_catalog_key`] 同判据——Glm
    /// 只有可用手机凭据走账号键；旧 web 凭据 / 过期无 refresh 的手机凭据
    /// 与无凭据一样走固定游客键 `glm-guest`（glm.rs catalog 按游客 token
    /// 拉取），否则游客目录被写进旧账号键（读侧拿不到），或拿过期账号
    /// 令牌请求目录（连游客刷新都不发起）。返回 None = 无凭据且非游客
    /// 厂商（调用方抛 AuthExpired）。
    fn catalog_refresh_material(
        vendor: WebVendor,
        credential: Option<WebCredential>,
    ) -> Option<(WebCredential, String)> {
        let glm_guest = || {
            Some((
                rclaw_llm::WebCredential::new(WebVendor::Glm, std::collections::BTreeMap::new()),
                "glm-guest".to_string(),
            ))
        };
        match credential {
            Some(credential) if vendor == WebVendor::Glm => {
                if Self::phone_credential_usable(vendor, Some(&credential)) {
                    let fingerprint = account_fingerprint(vendor, &credential);
                    Some((credential, fingerprint))
                } else {
                    glm_guest()
                }
            }
            Some(credential) => {
                let fingerprint = account_fingerprint(vendor, &credential);
                Some((credential, fingerprint))
            }
            // 清言游客模式（§33.6）：未登录也拉目录（glm.rs catalog 走游客
            // token）；指纹用固定合成身份，快照键稳定。
            None if vendor == WebVendor::Glm => glm_guest(),
            None => None,
        }
    }

    /// 普通会话闸门：与 [`Self::with_credential_gate`] 同锁序同屏障语义，但
    /// Glm 按聊天身份分流（游客身份可签票/外发）。
    pub fn with_chat_credential_gate<F, T>(&self, vendor: WebVendor, f: F) -> Option<T>
    where
        F: FnOnce(&PublishedCredential) -> T,
    {
        let slot = self.slots.get(&vendor)?;
        let guard = slot.state.lock().ok()?;
        if guard.barrier {
            return None;
        }
        let (credential, fingerprint) =
            Self::chat_identity_locked(vendor, guard.credential.clone());
        Some(f(&PublishedCredential {
            fingerprint,
            generation: guard.generation,
            credential,
        }))
    }

    /// 普通会话的「凭据 + 代际」快照（轮首用）：Glm 按聊天身份分流
    ///（游客=空凭据占位），其余厂商与 [`Self::credential_snapshot`] 同语义。
    pub fn chat_credential_snapshot(&self, vendor: WebVendor) -> Option<(WebCredential, u64)> {
        let slot = self.slots.get(&vendor)?;
        let guard = slot.state.lock().ok()?;
        let (credential, _) = Self::chat_identity_locked(vendor, guard.credential.clone());
        Some((credential, guard.generation))
    }

    /// 给定凭据快照按聊天身份语义算指纹（外发预览/确认与租约冻结同源；
    /// 不取厂商锁——调用方已持有同一快照）。
    pub fn chat_identity_fingerprint(vendor: WebVendor, credential: &WebCredential) -> String {
        let (credential, fingerprint) =
            Self::chat_identity_locked(vendor, Some(credential.clone()));
        let _ = credential;
        fingerprint
    }

    /// 外发预览/确认的票面指纹：Glm 按聊天身份语义（游客=`glm-guest:<id>`），
    /// 其余厂商照旧账号指纹。游客分流只对 Glm 成立——
    /// [`Self::chat_identity_fingerprint`] 对非 Glm 凭据一律回落游客，
    /// 不能无条件套用（会把其它厂商的票面指纹与租约指纹错开）。
    pub fn send_identity_fingerprint(vendor: WebVendor, credential: &WebCredential) -> String {
        if vendor == WebVendor::Glm {
            Self::chat_identity_fingerprint(vendor, credential)
        } else {
            account_fingerprint(vendor, credential)
        }
    }

    /// 普通会话的发送身份指纹（票据冻结/复核共用；屏障期返回 None）。
    pub fn chat_send_fingerprint(&self, vendor: WebVendor) -> Option<String> {
        let slot = self.slots.get(&vendor)?;
        let guard = slot.state.lock().ok()?;
        if guard.barrier {
            return None;
        }
        Some(Self::chat_identity_locked(vendor, guard.credential.clone()).1)
    }

    /// 普通会话准入：同 [`Self::admit_credential`]，但租约冻结聊天身份指纹，
    /// 且空凭据游客可准入。
    fn admit_chat(
        &self,
        vendor: WebVendor,
        generation: u64,
    ) -> Option<(WebCredential, CredentialLease)> {
        let slot = self.slots.get(&vendor)?.clone();
        let mut guard = slot.state.lock().ok()?;
        if guard.barrier || guard.generation != generation {
            return None;
        }
        let (credential, fingerprint) =
            Self::chat_identity_locked(vendor, guard.credential.clone());
        guard.active += 1;
        let epoch = guard.epoch.clone();
        drop(guard);
        Some((
            credential,
            CredentialLease {
                slot,
                vendor,
                generation,
                fingerprint,
                epoch,
                released: std::sync::atomic::AtomicBool::new(false),
            },
        ))
    }

    /// 普通会话的指定代际 Provider：游客空凭据可准入，租约冻结聊天身份指纹。
    pub fn chat_provider_at_generation(
        &self,
        model: &WebModel,
        generation: u64,
        effort: Option<String>,
        search: bool,
        captcha: Option<String>,
    ) -> Result<(Arc<WebProvider>, CredentialLease)> {
        let vendor = model.vendor();
        let (credential, lease) =
            self.admit_chat(vendor, generation)
                .ok_or_else(|| LlmError::Web {
                    kind: WebErrorKind::AuthExpired,
                    message: format!("{} 登录态已变化，请重新发送", vendor.label()),
                })?;
        if !credential.fields.is_empty() && credential.expired(now_secs()) {
            drop(lease);
            return Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: format!("{} 登录已过期，请重新登录", vendor.label()),
            });
        }
        let provider = WebProvider::new(model.clone(), credential, effort, search)?
            .with_cancel(lease.cancellation())
            .with_captcha(captcha);
        Ok((Arc::new(provider), lease))
    }

    /// 普通会话展示/查阅侧的目录键（锁外，读指纹缓存）：
    /// Glm 手机凭据→账号键；其余→固定游客键 `glm-guest`（与 refresh_catalog
    /// 写侧一致，r1-P1-1）。其它厂商照旧账号键。
    pub fn chat_catalog_key(&self, vendor: WebVendor) -> Option<String> {
        if vendor != WebVendor::Glm {
            return self.account_fingerprint(vendor);
        }
        let cached = self.cached_account(vendor);
        if cached.as_ref().is_some_and(Self::app_account_usable) {
            cached.and_then(|account| {
                (!account.fingerprint.is_empty()).then_some(account.fingerprint)
            })
        } else {
            Some("glm-guest".to_string())
        }
    }

    /// 缓存账号是否为**可用**的 app 手机号账号：与 [`Self::chat_catalog_key`]
    /// 同一判据（有效，或已知过期但持有 refresh）。
    fn app_account_usable(account: &CachedAccount) -> bool {
        account.is_phone_login
            && (!account
                .expires_at
                .map(|at| at <= now_secs())
                .unwrap_or(false)
                || account.has_refresh)
    }

    /// 清言：本地是否持有可用的 app 手机号账号（锁外，读指纹缓存；供选择器
    /// 标注「更换账号 / 退出账号」）。旧 web 凭据与已失效且无 refresh 的
    /// 手机凭据在聊天侧按游客处理，不算已登录账号。
    pub fn has_app_account(&self, vendor: WebVendor) -> bool {
        vendor == WebVendor::Glm
            && self
                .cached_account(vendor)
                .is_some_and(|account| Self::app_account_usable(&account))
    }

    /// 账号作用域（群聊席位/群聊总结/多模型广播派发）的**凭据本体**准入判据
    ///（r3-P0）：非 Glm 恒可；Glm 要求这份凭据是可用手机账号——glm::chat 对
    /// 旧网页凭据实际改走游客 token，账号票面授权不得以游客身份外发。供
    /// 「与租约同一份快照凭据」的派发前复核使用；槽位级布尔用
    /// [`Self::has_app_account`]。
    pub fn account_scope_credential_ok(vendor: WebVendor, credential: &WebCredential) -> bool {
        vendor != WebVendor::Glm || Self::phone_credential_usable(vendor, Some(credential))
    }

    /// 按给定账号指纹解析模型（不取厂商锁：供 [`Self::with_credential_gate`] 闭包使用）。
    pub fn resolve_at_fingerprint(&self, canonical: &str, fingerprint: &str) -> Option<WebModel> {
        // 游客发送指纹（glm-guest:<id>，票据冻结值）映射到固定目录键
        // glm-guest（r1-P1-1）：目录快照按固定键存取，发送指纹只用于票据。
        let fingerprint = if rclaw_llm::web::catalog::parse_canonical(canonical)
            .is_some_and(|(vendor, _)| vendor == WebVendor::Glm)
            && fingerprint.starts_with("glm-guest:")
        {
            "glm-guest"
        } else {
            fingerprint
        };
        let (vendor, _) = parse_canonical(canonical)?;
        let models = self
            .catalogs
            .read()
            .map(|registry| registry.models(vendor, Some(fingerprint)))
            .unwrap_or_else(|_| rclaw_llm::web::catalog::builtin_catalog(vendor));
        let found = models
            .into_iter()
            .find(|model| model.canonical == canonical);
        // r3-P1-c：账号态能力契约与 models() 同源（旧存量快照/内置清单同样收敛）。
        if vendor == WebVendor::Glm && self.has_app_account(vendor) {
            found.map(|model| {
                Self::clamp_glm_account_contract(vec![model])
                    .into_iter()
                    .next()
                    .expect("clamp preserves entries")
            })
        } else {
            found
        }
    }

    pub fn generation(&self, vendor: WebVendor) -> u64 {
        self.slots
            .get(&vendor)
            .and_then(|slot| slot.state.lock().ok())
            .map(|guard| guard.generation)
            .unwrap_or(0)
    }

    /// 当前账号指纹（读缓存，不取厂商锁；发布/清除时更新）。
    /// 可证明的账号身份：**只有**能确定稳定身份时才有值。缓存里有条目但指纹为
    /// 空表示「凭据已发布、身份未知」——这类凭据不得通过要求账号身份的授权/恢复
    /// （R15-07）。
    pub fn account_fingerprint(&self, vendor: WebVendor) -> Option<String> {
        self.cached_account(vendor)
            .and_then(|account| (!account.fingerprint.is_empty()).then_some(account.fingerprint))
    }

    fn cached_account(&self, vendor: WebVendor) -> Option<CachedAccount> {
        self.fingerprints
            .read()
            .ok()
            .and_then(|guard| guard.get(&vendor).cloned())
    }

    /// 发布/清除后刷新缓存（调用方必须已持有对应厂商锁）。
    fn set_fingerprint(&self, vendor: WebVendor, account: Option<CachedAccount>) {
        if let Ok(mut guard) = self.fingerprints.write() {
            match account {
                // 指纹为空也要保留：它记录「凭据已发布、到期时间已知」，只是无法
                // 证明账号身份；登录态与身份证明是两个问题（R15-07）。
                Some(account) => {
                    guard.insert(vendor, account);
                }
                None => {
                    guard.remove(&vendor);
                }
            }
        }
    }

    /// 登录态（读缓存，不取厂商锁：setter 会在会话变更锁内调用它）。
    pub fn login_state(&self, vendor: WebVendor) -> LoginState {
        if matches!(self.persistence(vendor), CredentialPersistence::Unavailable) {
            return LoginState::NeedsLogin;
        }
        match self.cached_account(vendor) {
            Some(account)
                if account
                    .expires_at
                    .map(|expiry| expiry > now_secs())
                    .unwrap_or(true) =>
            {
                LoginState::Ready
            }
            _ => LoginState::NeedsLogin,
        }
    }

    /// 发送前同步检查：凭据存在且未过期。
    pub fn ensure_ready(&self, vendor: WebVendor) -> Result<()> {
        // 清言分流（§33.6 + 方案 B）：无凭据/旧 web 凭据/已知过期且缺 refresh
        // 的手机凭据都以游客身份发送（放行）；手机凭据有效→放行；手机凭据
        // 已知过期但持有 refresh→报 AuthExpired，让 ensure_ready_with 的续期
        // 链路按同账号同代际先续期（r1-P0-4）。
        if vendor == WebVendor::Glm {
            if let Some(credential) = self.credential(vendor) {
                if rclaw_llm::web::vendors::glm::is_phone_credential(&credential)
                    && credential.expired(now_secs())
                    && credential.get("refresh_token").is_some()
                {
                    return Err(LlmError::Web {
                        kind: WebErrorKind::AuthExpired,
                        message: format!("{} 登录已过期，请重新登录", vendor.label()),
                    });
                }
            }
            return Ok(());
        }
        let Some(credential) = self.credential(vendor) else {
            return Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: format!("{} 尚未登录，请先完成登录", vendor.label()),
            });
        };
        if credential.expired(now_secs()) {
            return Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: format!("{} 登录已过期，请重新登录", vendor.label()),
            });
        }
        Ok(())
    }

    /// 保存凭据（登录成功 / 刷新后）：递增代际并广播。
    pub async fn save_credential(&self, credential: &WebCredential) -> Result<u64> {
        self.save_credential_if(credential, None).await
    }

    /// 保存凭据；`expected_generation` 为 Some 时在同一临界区内做 CAS，
    /// 防止旧的 refresh 结果覆盖换号/清除后的新状态。
    ///
    /// 保存 = 轮换屏障（§19.1）：置位 + 递增代际 + 撤销旧代，等在途传输全部
    /// 退出后才落盘并发布；期间不允许清除/再保存接管。
    async fn save_credential_if(
        &self,
        credential: &WebCredential,
        expected_generation: Option<u64>,
    ) -> Result<u64> {
        self.save_credential_if_with(credential, expected_generation, None)
            .await
    }

    /// 同 [`Self::save_credential_if`]，屏障等待观察执行取消令牌（A05/B5）：
    /// 取消经 `BarrierReleaser` Drop 复位屏障，不落库。
    async fn save_credential_if_with(
        &self,
        credential: &WebCredential,
        expected_generation: Option<u64>,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<u64> {
        let vendor = credential.vendor()?;
        let Some(slot) = self.slots.get(&vendor).cloned() else {
            return Err(LlmError::Config("未知厂商".to_string()));
        };
        let generation = {
            let mut guard = slot
                .state
                .lock()
                .map_err(|_| LlmError::Config("凭据状态锁损坏".to_string()))?;
            if guard.barrier {
                // 清除/轮换屏障：拒绝新保存（否则旧 clear 收尾会抹掉刚写入的新账号）。
                return Err(LlmError::Web {
                    kind: WebErrorKind::AuthExpired,
                    message: "登录态正在变更，请稍后重试".to_string(),
                });
            }
            if let Some(expected) = expected_generation {
                if guard.generation != expected {
                    // CAS 冲突不是「上游判定失效」：调用方不得据此清除当前凭据。
                    return Err(LlmError::Web {
                        kind: WebErrorKind::Unavailable,
                        message: "登录态已被其它操作更新，请重试".to_string(),
                    });
                }
            }
            guard.barrier = true;
            guard.generation += 1;
            // 轮换：旧代际的在途请求收到取消信号（结果一律丢弃）。
            guard.epoch.cancel();
            guard.epoch = Arc::new(tokio_util::sync::CancellationToken::new());
            guard.generation
        };
        // 屏障守卫：等待阶段是 await 点，future 被丢弃也要复位屏障。
        let mut barrier_guard = BarrierReleaser::new(slot.clone(), generation);
        // 等待旧代传输退出（上限 10s）：返回时旧代不可能还在执行。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let active = slot.state.lock().map(|guard| guard.active).unwrap_or(0);
            if active == 0 {
                break;
            }
            if let Some(token) = cancel {
                // 执行取消同样打断屏障等待（A05/B5）：不落库，屏障由守卫复位。
                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        return Err(LlmError::StreamAborted("已取消".to_string()));
                    }
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            } else {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if tokio::time::Instant::now() >= deadline {
                // 屏障复位统一交给 `barrier_guard`（Drop 里按代际判定所有权），
                // 这里不重复手清（B9）。
                return Err(LlmError::Web {
                    kind: WebErrorKind::AuthExpired,
                    message: format!(
                        "{} 仍有在途请求未停止，凭据未更新；请稍后重试",
                        vendor.label()
                    ),
                });
            }
        }
        if cancel.map(|token| token.is_cancelled()).unwrap_or(false) {
            return Err(LlmError::StreamAborted("已取消".to_string()));
        }
        let result = self.store.save(vendor, credential);
        let published = {
            let mut guard = slot
                .state
                .lock()
                .map_err(|_| LlmError::Config("凭据状态锁损坏".to_string()))?;
            if guard.generation == generation {
                guard.barrier = false;
                if result.is_ok() {
                    guard.credential = Some(credential.clone());
                    // 指纹缓存与凭据在同一临界区更新：并发旧代发布不会事后覆盖新值，
                    // 未发布/失败分支也不会写坏缓存（R14-01）。
                    self.set_fingerprint(
                        vendor,
                        Some(CachedAccount {
                            fingerprint: account_fingerprint(vendor, credential),
                            expires_at: credential.expires_at,
                            is_phone_login: vendor == WebVendor::Glm
                                && rclaw_llm::web::vendors::glm::is_phone_credential(credential),
                            has_refresh: credential.get("refresh_token").is_some(),
                        }),
                    );
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        // 已自行复位屏障：守卫不再干预。
        barrier_guard.disarm();
        result?;
        if !published {
            return Err(LlmError::Web {
                kind: WebErrorKind::Unavailable,
                message: "登录态已被其它操作更新，请重试".to_string(),
            });
        }
        self.emit(WebEvent::CredentialChanged {
            vendor: vendor.id().to_string(),
            generation,
        });
        Ok(generation)
    }

    /// 清除凭据 = 屏障：置位 + 递增代际 + 删除，并等待在途请求退出（上限 10s）。
    pub async fn clear_credential(&self, vendor: WebVendor) -> Result<()> {
        self.clear_credential_if(vendor, None).await.map(|_| ())
    }

    /// 条件清除：仅当当前代际 == `expected` 时执行（启动校验用，避免误删新登录）。
    /// 代际不符（换号/刷新/另一段清除）→ 返回 `false`，不动任何状态。
    pub(crate) async fn clear_credential_if(
        &self,
        vendor: WebVendor,
        expected: Option<u64>,
    ) -> Result<bool> {
        self.clear_credential_if_with(vendor, expected, None).await
    }

    /// 同 [`Self::clear_credential_if`]，屏障等待与删除前检查观察执行取消（B5）。
    pub(crate) async fn clear_credential_if_with(
        &self,
        vendor: WebVendor,
        expected: Option<u64>,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<bool> {
        let Some(slot) = self.slots.get(&vendor).cloned() else {
            return Ok(false);
        };
        let clear_generation = {
            let mut guard = slot
                .state
                .lock()
                .map_err(|_| LlmError::Config("凭据状态锁损坏".to_string()))?;
            if guard.barrier {
                // 另一段清除已接管：拒绝并发清除，避免重复删盘/交错收尾。
                return Err(LlmError::Web {
                    kind: WebErrorKind::Unavailable,
                    message: format!("{} 登录态正在变更，请稍后重试", vendor.label()),
                });
            }
            if let Some(expected) = expected {
                if guard.generation != expected {
                    return Ok(false);
                }
            }
            guard.barrier = true;
            guard.generation += 1;
            // 取消旧代际在途请求；凭据等 active==0 后再删。
            guard.epoch.cancel();
            guard.epoch = Arc::new(tokio_util::sync::CancellationToken::new());
            guard.generation
        };
        // 屏障守卫：等待阶段是 await 点，future 被丢弃也要复位屏障。
        let mut barrier_guard = BarrierReleaser::new(slot.clone(), clear_generation);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let active = slot.state.lock().map(|guard| guard.active).unwrap_or(0);
            if active == 0 {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                // 屏障期间不删盘、不恢复旧凭据：明确报错，调用方可重试。
                // 屏障复位由 `barrier_guard` 统一负责（B9）。
                return Err(LlmError::Web {
                    kind: WebErrorKind::AuthExpired,
                    message: format!(
                        "{} 仍有在途请求未停止，凭据未清除；请稍后重试",
                        vendor.label()
                    ),
                });
            }
            if let Some(token) = cancel {
                // 执行取消打断清除等待（B5）：不删盘，屏障由守卫复位。
                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        return Err(LlmError::StreamAborted("已取消".to_string()));
                    }
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            } else {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        if cancel.map(|token| token.is_cancelled()).unwrap_or(false) {
            return Err(LlmError::StreamAborted("已取消".to_string()));
        }
        let result = self.store.clear(vendor);
        let finalized = {
            let mut guard = slot
                .state
                .lock()
                .map_err(|_| LlmError::Config("凭据状态锁损坏".to_string()))?;
            // 只由「仍是屏障持有者」的那一段收尾；磁盘清除失败时保留内存凭据
            //（宁可两边都还在，也不要内存已空、磁盘还留着造成分叉）。
            if guard.generation == clear_generation {
                guard.barrier = false;
                if result.is_ok() {
                    guard.credential = None;
                    self.set_fingerprint(vendor, None);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        // 已自行复位屏障：守卫不再干预。
        barrier_guard.disarm();
        if finalized {
            // 直接用本次清除的代际（R16-05）：此时再查 `generation()` 可能读到
            // 并发新发布/清除的值，事件与实际清除不符。
            self.emit(WebEvent::CredentialChanged {
                vendor: vendor.id().to_string(),
                generation: clear_generation,
            });
        }
        result?;
        Ok(true)
    }

    /// 按代际条件清除（登录发布被取消时只回滚自己写入的那一代）。
    pub async fn clear_credential_if_generation(
        &self,
        vendor: WebVendor,
        generation: u64,
    ) -> Result<bool> {
        self.clear_credential_if(vendor, Some(generation)).await
    }

    /// 登录提交：只在「开始登录时的凭据代际未变」时发布（登录取消/换号即失败）。
    pub async fn save_login_credential_if(
        &self,
        credential: &WebCredential,
        expected_generation: u64,
    ) -> Result<u64> {
        self.save_credential_if(credential, Some(expected_generation))
            .await
    }

    /// 尝试用 refresh token 续期；失败返回原始错误（调用方决定是否引导重登）。
    pub async fn refresh_credential(&self, vendor: WebVendor) -> Result<WebCredential> {
        let (credential, generation) =
            self.credential_snapshot(vendor)
                .ok_or_else(|| LlmError::Web {
                    kind: WebErrorKind::AuthExpired,
                    message: format!("{} 尚未登录", vendor.label()),
                })?;
        let fingerprint = account_fingerprint(vendor, &credential);
        let new_generation = self
            .refresh_for(vendor, generation, &fingerprint, None)
            .await?;
        Ok(self
            .credential_at_generation(vendor, new_generation)
            .unwrap_or(credential))
    }

    /// 只接管「原代际 + 原账号」的续期：CAS 成功后返回实际发布代际。
    ///
    /// - 准入与客户端代际绑定同一次比较；
    /// - 刷新结果必须仍是同一非空稳定身份（换号即丢弃）；
    /// - 发布用 `save_credential_if` 的屏障与 CAS，代际不符返回错误。
    pub async fn refresh_for(
        &self,
        vendor: WebVendor,
        expected_generation: u64,
        expected_fingerprint: &str,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<u64> {
        let (credential, generation) =
            self.credential_snapshot(vendor)
                .ok_or_else(|| LlmError::Web {
                    kind: WebErrorKind::AuthExpired,
                    message: format!("{} 尚未登录", vendor.label()),
                })?;
        if generation != expected_generation || expected_fingerprint.is_empty() {
            return Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: format!("{} 登录态已变化，请重新发送", vendor.label()),
            });
        }
        // 续期也是带凭据的传输：登记为在途，撤销期间返回的结果一律丢弃。
        let lease = self
            .admit(vendor, generation)
            .ok_or_else(|| LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: format!("{} 登录态正在变更，请稍后重试", vendor.label()),
            })?;
        if lease.fingerprint() != expected_fingerprint {
            drop(lease);
            return Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: format!("{} 账号已变化，续期已取消", vendor.label()),
            });
        }
        let epoch = lease.cancellation();
        // 先撤销优先：执行取消（用户停止/轮次终结）与厂商撤销同时观察，
        // 任一触发都不得再启动或继续续期传输（§19.1）。
        let refreshed = tokio::select! {
            biased;
            _ = async {
                match cancel {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            } => Err(LlmError::StreamAborted("已取消".to_string())),
            _ = epoch.cancelled() => Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: "登录态已变化，本次续期已中止".to_string(),
            }),
            result = vendors::refresh(&credential, Some(&epoch)) => result,
        };
        let revoked = !lease.check();
        drop(lease);
        let refreshed = refreshed?;
        if revoked {
            return Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: "登录态已变化，本次续期结果已丢弃".to_string(),
            });
        }
        // 发布前再看一眼执行取消：网络返回后用户已停止/轮次已终结，就不得再落库
        //（否则取消后仍会换掉凭据并对下一轮生效，A05）。
        if cancel.map(|token| token.is_cancelled()).unwrap_or(false) {
            return Err(LlmError::StreamAborted("已取消".to_string()));
        }
        let refreshed_fingerprint = account_fingerprint(vendor, &refreshed);
        if refreshed_fingerprint.is_empty() || refreshed_fingerprint != expected_fingerprint {
            return Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: format!("{} 续期后账号身份不一致，结果已丢弃", vendor.label()),
            });
        }
        // 同一临界区 CAS：期间换号/清除/重登都会使代际变化，旧刷新结果丢弃。
        self.save_credential_if_with(&refreshed, Some(generation), cancel)
            .await
    }

    /// 提交闸门：在厂商锁内复核「未进入屏障且代际未变」后执行 `commit`。
    ///
    /// 锁序固定为 `vendor 锁 → chat/存储写锁`（§18.1/§19.1）；返回 None 表示
    /// 代际已变/正在清除，调用方必须丢弃结果。
    pub fn commit_with<F, T>(&self, vendor: WebVendor, generation: u64, commit: F) -> Option<T>
    where
        F: FnOnce() -> T,
    {
        let slot = self.slots.get(&vendor)?;
        let guard = slot.state.lock().ok()?;
        if guard.barrier || guard.generation != generation {
            return None;
        }
        Some(commit())
    }

    /// 多厂商提交闸门（R19-04/R19-08）：按**厂商 id 排序**逐个取槽锁并复核
    /// 「未进屏障且代际未变」，全部门通过后执行 `commit`；任一失配/屏障/锁毒化
    /// 返回 None（不执行，也不持有任何锁）。排序固定锁序，避免并发调用成环。
    /// 槽锁是 std 锁：闭包内不得 await。
    pub fn with_gates<F, T>(&self, generations: &[(WebVendor, u64)], commit: F) -> Option<T>
    where
        F: FnOnce() -> T,
    {
        let mut ordered: Vec<(WebVendor, u64)> = generations.to_vec();
        ordered.sort_by(|left, right| left.0.id().cmp(right.0.id()));
        ordered.dedup_by(|left, right| left.0 == right.0);
        let mut guards = Vec::with_capacity(ordered.len());
        for (vendor, generation) in &ordered {
            let slot = self.slots.get(vendor)?;
            let guard = match slot.state.lock() {
                Ok(guard) => guard,
                Err(_) => return None,
            };
            if guard.barrier || guard.generation != *generation {
                return None;
            }
            guards.push(guard);
        }
        Some(commit())
    }

    /// 一次锁内取「凭据 + 准入额度」：不得先读快照再另锁准入（中间可换号）。
    fn admit_credential(
        &self,
        vendor: WebVendor,
        generation: u64,
    ) -> Option<(WebCredential, CredentialLease)> {
        let slot = self.slots.get(&vendor)?.clone();
        let mut guard = slot.state.lock().ok()?;
        if guard.barrier || guard.generation != generation {
            return None;
        }
        let credential = match guard.credential.clone() {
            Some(credential) => credential,
            // 清言游客模式（§33.6）：未登录也放行，发送走 glm.rs 的游客
            // token（空凭据仅作占位；聊天材料按指纹进程级缓存，与凭据
            // 内容无关）。
            None if vendor == WebVendor::Glm => {
                rclaw_llm::WebCredential::new(WebVendor::Glm, std::collections::BTreeMap::new())
            }
            None => return None,
        };
        guard.active += 1;
        let epoch = guard.epoch.clone();
        let fingerprint = account_fingerprint(vendor, &credential);
        drop(guard);
        Some((
            credential,
            CredentialLease {
                slot,
                vendor,
                generation,
                fingerprint,
                epoch,
                released: AtomicBool::new(false),
            },
        ))
    }

    /// 准入一次副作用（上传/建会话/生成/重试/答复提交）。
    pub fn admit(&self, vendor: WebVendor, generation: u64) -> Option<CredentialLease> {
        self.admit_credential(vendor, generation)
            .map(|(_, lease)| lease)
    }

    /// 当前展示的模型清单（live 同账号优先，否则内置 fallback）。
    pub fn models(&self, vendor: WebVendor) -> Vec<WebModel> {
        let fingerprint = self.chat_catalog_key(vendor);
        let models = self
            .catalogs
            .read()
            .map(|registry| registry.models(vendor, fingerprint.as_deref()))
            .unwrap_or_else(|_| rclaw_llm::web::catalog::builtin_catalog(vendor));
        if vendor == WebVendor::Glm && self.has_app_account(vendor) {
            Self::clamp_glm_account_contract(models)
        } else {
            models
        }
    }

    /// 清言账号态的目录能力契约（r3-P1-c）：llj ChatRequestParam 不携带
    /// selected_model/chat_mode/联网字段——账号态下无论目录来源（live 刷新/
    /// 回退/旧版存量快照/内置清单），思考档与联网能力一律收敛为「off 档 +
    /// 无联网」。模型条目列表形状保留：派发忽略所选模型，收缩列表会破坏
    /// 未决票据的按指纹解析；能力面收敛后用户不再能选中「会被静默忽略」
    /// 的思考档/联网选项。
    fn clamp_glm_account_contract(models: Vec<WebModel>) -> Vec<WebModel> {
        models
            .into_iter()
            .map(|mut model| {
                model.thinking_levels = vec!["off".to_string()];
                model.web_search = false;
                // r4-P2：旧版存量快照可能带非 off 的 default_thinking——
                // normalize_effort(None) 会沿用它，一并在读侧收敛。
                model.default_thinking = None;
                model
            })
            .collect()
    }

    pub fn catalog_is_live(&self, vendor: WebVendor) -> bool {
        let fingerprint = self.chat_catalog_key(vendor);
        self.catalogs
            .read()
            .map(|registry| registry.is_live(vendor, fingerprint.as_deref()))
            .unwrap_or(false)
    }

    /// 按 canonical id 解析模型（live → fallback）。
    pub fn resolve(&self, canonical: &str) -> Option<WebModel> {
        let (vendor, _) = parse_canonical(canonical)?;
        self.models(vendor)
            .into_iter()
            .find(|model| model.canonical == canonical)
    }

    /// 构造一次性 Provider（凭据代际被冻结进 lease）。
    pub fn provider(
        &self,
        model: &WebModel,
        effort: Option<String>,
        search: bool,
        captcha: Option<String>,
    ) -> Result<(Arc<WebProvider>, CredentialLease)> {
        let vendor = model.vendor();
        let generation = self
            .credential_snapshot(vendor)
            .map(|(_, generation)| generation)
            .ok_or_else(|| LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: format!("{} 尚未登录，请先完成登录", vendor.label()),
            })?;
        self.provider_at_generation(model, generation, effort, search, captcha)
    }

    /// 只能构造「指定代际」的 Provider：续期/回执在这里复核目标仍在。
    pub fn provider_at_generation(
        &self,
        model: &WebModel,
        generation: u64,
        effort: Option<String>,
        search: bool,
        captcha: Option<String>,
    ) -> Result<(Arc<WebProvider>, CredentialLease)> {
        let vendor = model.vendor();
        let (credential, lease) =
            self.admit_credential(vendor, generation)
                .ok_or_else(|| LlmError::Web {
                    kind: WebErrorKind::AuthExpired,
                    message: format!("{} 登录态已变化，请重新发送", vendor.label()),
                })?;
        if credential.expired(now_secs()) {
            drop(lease);
            return Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: format!("{} 登录已过期，请重新登录", vendor.label()),
            });
        }
        let provider = WebProvider::new(model.clone(), credential, effort, search)?
            .with_cancel(lease.cancellation())
            .with_captcha(captcha);
        Ok((Arc::new(provider), lease))
    }

    /// 刷新并持久化 live 目录（完整拉取才替换；失败保留旧目录并标 stale）。
    ///
    /// 序号推进、凭据/代际快照同一个厂商锁内完成；发布与 stale 标记走
    /// [`Self::publish_catalog_if_current`]，在同一把锁内校验身份与序号（§21.2）。
    pub async fn refresh_catalog(&self, vendor: WebVendor) -> Result<usize> {
        let (credential, fingerprint, generation, seq) = {
            let Some(slot) = self.slots.get(&vendor) else {
                return Err(LlmError::Config("未知厂商".to_string()));
            };
            let mut guard = slot
                .state
                .lock()
                .map_err(|_| LlmError::Config("登录态锁已毒化".to_string()))?;
            // 屏障期间拒绝准入：不能拿还没发布的账号去拉目录。
            if guard.barrier {
                return Err(LlmError::Web {
                    kind: WebErrorKind::Unavailable,
                    message: format!("{} 登录态正在变更，请稍后重试", vendor.label()),
                });
            }
            let Some((credential, fingerprint)) =
                Self::catalog_refresh_material(vendor, guard.credential.clone())
            else {
                return Err(LlmError::Web {
                    kind: WebErrorKind::AuthExpired,
                    message: format!("{} 尚未登录，无法刷新模型列表", vendor.label()),
                });
            };
            guard.catalog_seq = guard.catalog_seq.saturating_add(1);
            (credential, fingerprint, guard.generation, guard.catalog_seq)
        };
        match self
            .refresh_catalog_inner(vendor, credential, fingerprint.clone(), generation, seq)
            .await
        {
            Ok(count) => Ok(count),
            Err(error) => {
                // 失败只标「发起这次刷新时」的账号/代际/序号：迟到失败不覆盖新结果。
                if !fingerprint.is_empty() {
                    let _ = self.publish_catalog_if_current(vendor, generation, seq, || {
                        self.mark_catalog_stale_locked(vendor, &fingerprint)
                    });
                }
                Err(error)
            }
        }
    }

    /// 在同一把厂商锁内复核「屏障/代际/刷新序号」后才执行发布（内存+KV）。
    ///
    /// 发布闭包返回 `Err` 表示持久化失败：调用方必须把本次刷新视为失败
    /// （内存不得先于 KV 生效，否则重启后目录消失）。
    fn publish_catalog_if_current<F, T>(
        &self,
        vendor: WebVendor,
        generation: u64,
        seq: u64,
        publish: F,
    ) -> Option<std::result::Result<T, String>>
    where
        F: FnOnce() -> std::result::Result<T, String>,
    {
        let slot = self.slots.get(&vendor)?;
        let guard = slot.state.lock().ok()?;
        if guard.barrier || guard.generation != generation || guard.catalog_seq != seq {
            return None;
        }
        Some(publish())
    }

    /// 把已有快照标记为 stale（调用方必须已持厂商锁并通过发布闸门）。
    ///
    /// 与 live 发布同一顺序：先拿到有效存储并写 KV，成功后才换内存；任一步失败
    /// 都保持原状（脏标记下一轮再试），不允许「内存 stale、重启后 live」（B11）。
    fn mark_catalog_stale_locked(
        &self,
        vendor: WebVendor,
        fingerprint: &str,
    ) -> std::result::Result<(), String> {
        let Some(session) = self.session.lock().ok().and_then(|guard| guard.clone()) else {
            return Err("会话存储未启用，模型列表状态未更新".to_string());
        };
        // 先取目录**写锁**再写 KV（B11）：KV 成功后只剩不可失败的内存替换，
        // 不会出现「已写盘但发布失败」的中间态。锁序 vendor → catalogs → sqlite。
        let mut registry = self
            .catalogs
            .write()
            .map_err(|_| "模型列表锁损坏".to_string())?;
        let snapshot = match registry.snapshot(vendor).cloned() {
            Some(snapshot) if snapshot.account_fingerprint == *fingerprint => snapshot,
            _ => return Ok(()),
        };
        let mut stale = snapshot;
        stale.fetched_at = 0;
        stale.source = rclaw_llm::web::catalog::CatalogSource::Fallback;
        let value =
            serde_json::to_value(&stale).map_err(|error| format!("序列化模型列表失败: {error}"))?;
        session
            .journal()
            .kv_set(&catalog_key(vendor, &stale.account_fingerprint), &value)
            .map_err(|error| format!("保存模型列表失败: {error}"))?;
        // KV 成功后：同指纹才替换（期间新结果已发布则保留新结果），不可失败。
        if let Some(current) = registry.snapshot(vendor) {
            if current.account_fingerprint == stale.account_fingerprint {
                registry.insert(stale);
            }
        }
        Ok(())
    }

    async fn refresh_catalog_inner(
        &self,
        vendor: WebVendor,
        credential: WebCredential,
        fingerprint: String,
        start_generation: u64,
        seq: u64,
    ) -> Result<usize> {
        let Some(lease) = self.admit(vendor, start_generation) else {
            return Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: format!("{} 登录态正在变更，请稍后重试", vendor.label()),
            });
        };
        if fingerprint.is_empty() {
            return Err(LlmError::Web {
                kind: WebErrorKind::Unavailable,
                message: format!(
                    "{} 凭据中无法确定稳定账号身份，模型列表保持内置清单",
                    vendor.label()
                ),
            });
        }
        let epoch = lease.cancellation();
        let fetched = tokio::select! {
            _ = epoch.cancelled() => Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: "登录态已变化，本次模型列表拉取已中止".to_string(),
            }),
            result = vendors::catalog(&credential, Some(&epoch)) => result,
        };
        let revoked = !lease.check();
        drop(lease);
        if revoked {
            return Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: format!("{} 登录态已变化，本次模型列表未替换", vendor.label()),
            });
        }
        let mut models = fetched?;
        // canonical 按本方规则重算，不信任远端返回值。
        for model in &mut models {
            model.canonical = canonical_id(vendor, &model.vendor_model);
        }
        let snapshot = rclaw_llm::web::catalog::WebCatalogSnapshot {
            vendor: vendor.id().to_string(),
            account_fingerprint: fingerprint.clone(),
            models: models.clone(),
            fetched_at: now_secs(),
            complete: true,
            source: CatalogSource::Live,
        };
        // 发布与代际/序号复核在同一把厂商锁内：拉取期间换号/刷新/清除、
        // 或更新的刷新已推进序号，本次结果都不得覆盖当前状态（§21.2）。
        // 持久化先于内存：KV 写失败时本次刷新按失败处理（否则内存 live、重启后消失）。
        let published = self.publish_catalog_if_current(vendor, start_generation, seq, || {
            let value = serde_json::to_value(&snapshot)
                .map_err(|error| format!("序列化模型列表失败: {error}"))?;
            // 没有可用存储就不能算发布成功：否则内存 live、重启后消失（B11）。
            let session = self
                .session
                .lock()
                .ok()
                .and_then(|guard| guard.clone())
                .ok_or_else(|| "会话存储未启用，模型列表未保存".to_string())?;
            // 先取目录写锁再写 KV（B11）：KV 成功后只剩不可失败的内存替换。
            let mut registry = self
                .catalogs
                .write()
                .map_err(|_| "模型列表锁损坏".to_string())?;
            session
                .journal()
                .kv_set(&catalog_key(vendor, &fingerprint), &value)
                .map_err(|error| format!("保存模型列表失败: {error}"))?;
            registry.insert(snapshot.clone());
            Ok::<(), String>(())
        });
        match published {
            None => {
                return Err(LlmError::Web {
                    kind: WebErrorKind::Unavailable,
                    message: format!(
                        "{} 登录态或刷新顺序已变化，本次模型列表未替换",
                        vendor.label()
                    ),
                })
            }
            Some(Err(error)) => {
                return Err(LlmError::Web {
                    kind: WebErrorKind::Unavailable,
                    message: format!("{} 模型列表未更新：{error}", vendor.label()),
                })
            }
            Some(Ok(())) => {}
        }
        self.emit(WebEvent::CatalogUpdated {
            vendor: vendor.id().to_string(),
        });
        Ok(models.len())
    }

    /// 目录是否过期（24h）。
    pub fn catalog_stale(&self, vendor: WebVendor) -> bool {
        let fingerprint = self.chat_catalog_key(vendor);
        self.catalogs
            .read()
            .ok()
            .and_then(|registry| registry.snapshot(vendor).cloned())
            .map(|snapshot| {
                snapshot.is_stale(now_secs(), CATALOG_MAX_AGE_SECS)
                    || Some(snapshot.account_fingerprint) != fingerprint
            })
            .unwrap_or(true)
    }

    /// 标记某厂商需要重新登录（只在明确失效时调用）。
    pub fn mark_login_needed(&self, vendor: WebVendor, chat_id: &str, send_id: &str) {
        if let Ok(mut guard) = self.login_needed.lock() {
            let entry = LoginNeeded {
                vendor: vendor.id().to_string(),
                chat_id: chat_id.to_string(),
                send_id: send_id.to_string(),
            };
            if !guard.iter().any(|item| {
                item.vendor == entry.vendor
                    && item.chat_id == entry.chat_id
                    && item.send_id == entry.send_id
            }) {
                guard.push(entry);
            }
        }
    }

    /// 只领取某会话的通知（后台会话失败不被当前页面消费掉）。
    pub fn take_login_needed_for(&self, chat_id: &str) -> Option<LoginNeeded> {
        let Ok(mut guard) = self.login_needed.lock() else {
            return None;
        };
        let position = guard.iter().position(|item| item.chat_id == chat_id)?;
        Some(guard.remove(position))
    }

    /// 取走一个待提示的通知（前端轮询消费；每次只返回一个）。
    pub fn take_login_needed(&self) -> Option<LoginNeeded> {
        self.login_needed
            .lock()
            .ok()
            .and_then(|mut guard| (!guard.is_empty()).then(|| guard.remove(0)))
    }

    /// 挂起被验证码拦截的发送，返回 `(prompt_id, 等待结果)`。
    pub fn park_captcha(
        &self,
        send_id: &str,
        vendor: WebVendor,
        fingerprint: String,
        generation: u64,
    ) -> (String, u64, oneshot::Receiver<CaptchaResolution>) {
        let prompt_id = format!(
            "captcha-{}-{}",
            now_millis(),
            self.next_prompt.fetch_add(1, Ordering::SeqCst)
        );
        let (sender, receiver) = oneshot::channel();
        if let Ok(mut guard) = self.captcha.lock() {
            // 只保留一个未决提示（同一时刻只服务一个发送）。被顶掉的 prompt 也要
            // 记墓碑：它可能已经开过窗，绝不能再拉起验证页（A11）。
            let replaced: Vec<(String, bool)> = guard
                .values()
                .map(|prompt| (prompt.prompt_id.clone(), prompt.window_opened))
                .collect();
            for (old_id, opened) in replaced {
                if opened {
                    self.mark_captcha_terminated(&old_id);
                }
            }
            guard.clear();
            guard.insert(
                prompt_id.clone(),
                CaptchaPrompt {
                    prompt_id: prompt_id.clone(),
                    send_id: send_id.to_string(),
                    vendor,
                    fingerprint,
                    generation,
                    created_at: now_secs(),
                    window_opened: false,
                    resolver: sender,
                },
            );
        }
        self.emit(WebEvent::CaptchaRequired {
            prompt_id: prompt_id.clone(),
            vendor: vendor.id().to_string(),
            send_id: send_id.to_string(),
        });
        (prompt_id, generation, receiver)
    }

    /// 原子占用某 prompt 的窗口资格：同一 prompt 只允许开一次窗。
    pub fn claim_captcha_window(&self, prompt_id: &str) -> bool {
        if self.captcha_terminated(prompt_id) {
            return false;
        }
        let Ok(mut guard) = self.captcha.lock() else {
            return false;
        };
        // 领取与终态同一把锁：期间被终结的 prompt 不能再开窗。
        match guard.get_mut(prompt_id) {
            Some(prompt) if !prompt.window_opened => {
                prompt.window_opened = true;
                true
            }
            _ => false,
        }
    }

    /// 开窗失败/取消时归还资格，允许重新拉起。
    pub fn release_captcha_window(&self, prompt_id: &str) {
        if let Ok(mut guard) = self.captcha.lock() {
            if let Some(prompt) = guard.get_mut(prompt_id) {
                prompt.window_opened = false;
            }
        }
    }

    /// 验证窗口回调：首个终态生效；账号/代际变化时 Completed 降级为 Failed。
    pub fn resolve_captcha(&self, prompt_id: &str, outcome: CaptchaResolution) -> bool {
        let Ok(mut guard) = self.captcha.lock() else {
            return false;
        };
        let Some(prompt) = guard.remove(prompt_id) else {
            return false;
        };
        let window_was_open = prompt.window_opened;
        let resolved = match outcome {
            CaptchaResolution::Completed(token) => {
                let fresh = now_secs().saturating_sub(prompt.created_at) <= CAPTCHA_TTL_SECS;
                let fingerprint_ok = self
                    .account_fingerprint(prompt.vendor)
                    .map(|fingerprint| fingerprint == prompt.fingerprint)
                    .unwrap_or(false);
                let generation_ok = self.generation(prompt.vendor) == prompt.generation;
                if fresh && fingerprint_ok && generation_ok {
                    CaptchaResolution::Completed(token)
                } else {
                    CaptchaResolution::Failed
                }
            }
            other => other,
        };
        let accepted = matches!(resolved, CaptchaResolution::Completed(_));
        let label = match &resolved {
            CaptchaResolution::Completed(_) => "completed",
            CaptchaResolution::Cancelled => "cancelled",
            CaptchaResolution::TimedOut => "timed_out",
            CaptchaResolution::Failed => "failed",
        };
        if window_was_open {
            // 终态之后不得再开窗；宿主据此关闭已启动的验证页。
            // 必须在同一把 prompt 锁内先写墓碑再解锁，否则并发开窗能插入（A11）。
            self.mark_captcha_terminated(prompt_id);
        }
        let _ = prompt.resolver.send(resolved);
        drop(guard);
        self.emit(WebEvent::CaptchaFinished {
            prompt_id: prompt_id.to_string(),
            outcome: label.to_string(),
        });
        // Completed 被校验失败降级为 Failed 时返回 false：前端不得把它当「完成」。
        accepted
    }

    /// 记录「已终结」的 prompt（有界，避免无限增长）。
    fn mark_captcha_terminated(&self, prompt_id: &str) {
        if let Ok(mut guard) = self.captcha_terminated.lock() {
            if !guard.iter().any(|item| item == prompt_id) {
                guard.push_back(prompt_id.to_string());
            }
            while guard.len() > 64 {
                guard.pop_front();
            }
        }
    }

    /// 该 prompt 是否已终结且当时窗口已开启（迟到的开窗必须拒绝）。
    pub fn captcha_terminated(&self, prompt_id: &str) -> bool {
        self.captcha_terminated
            .lock()
            .map(|guard| guard.iter().any(|item| item == prompt_id))
            .unwrap_or(true)
    }

    pub fn pending_captcha(&self) -> Option<(String, String, String)> {
        self.captcha.lock().ok().and_then(|guard| {
            guard.values().next().map(|prompt| {
                (
                    prompt.prompt_id.clone(),
                    prompt.vendor.id().to_string(),
                    prompt.send_id.clone(),
                )
            })
        })
    }

    /// 启动时对未知 TTL 凭据做身份校验：只有明确无效才清除。
    pub async fn verify_or_clear(&self, vendor: WebVendor) {
        let Some((credential, generation)) = self.credential_snapshot(vendor) else {
            return;
        };
        if credential.expires_at.is_some() {
            return; // 已知 exp：按时间戳判定，无需联网
        }
        let Some(lease) = self.admit(vendor, generation) else {
            return;
        };
        let epoch = lease.cancellation();
        let verified = tokio::select! {
            _ = epoch.cancelled() => Ok(false),
            result = vendors::verify(&credential, Some(&epoch)) => result,
        };
        let revoked = !lease.check();
        drop(lease);
        if revoked {
            return;
        }
        match verified {
            Ok(true) => {}
            Ok(false) => {
                // 只清除「被验证的那一代」：等待期间新登录/换号不会被误删。
                match self.clear_credential_if(vendor, Some(generation)).await {
                    Ok(true) => {
                        tracing::info!(
                            vendor = vendor.id(),
                            "网页模型登录态明确失效，清除并等待重登"
                        )
                    }
                    Ok(false) => tracing::info!(
                        vendor = vendor.id(),
                        "身份校验返回失效，但登录态已被其它操作更新，保留新状态"
                    ),
                    Err(error) => {
                        tracing::warn!(vendor = vendor.id(), %error, "清除失效凭据失败")
                    }
                }
            }
            Err(error) => {
                tracing::debug!(vendor = vendor.id(), %error, "身份校验无法完成，保留凭据");
            }
        }
    }

    /// 过期凭据先尝试 refresh；失败 → 需要重登。
    pub async fn ensure_ready_async(&self, vendor: WebVendor) -> Result<()> {
        self.ensure_ready_with_cancel(vendor, None).await
    }

    /// 到期前主动续期（2026-12-09，问题 5 修复的 z.ai 半边）：
    ///
    /// z.ai 的续期端点 `/api/v1/auths/` 按**请求方 token 自身的过期时间**校验
    /// ——过期后再续期必然 401，进而被 [`Self::ensure_ready_with_cancel`] 按
    /// 「明确失效」清凭据，表现成「隔一阵必掉登录」。必须在提前量窗口内、
    /// token 仍有效时续期（浏览器正是这样维持长期登录的；kimi 同样受益——
    /// refresh token 的轮换在有效期内持续滚动）。
    ///
    /// 在**预览时**调用（票据随新代际签出，派发期不再回跳 egress_changed）；
    /// 失败静默：窗口内旧 token 仍可用，真正过期由派发前的失败路径兜底。
    /// 与过期路径共用同一把厂商续期闸门（singleflight）。
    pub async fn ensure_ready_proactive(&self, vendor: WebVendor) {
        if !vendor.refreshable() {
            return;
        }
        let Some(credential) = self.credential(vendor) else {
            return;
        };
        let Some(expires_at) = credential.expires_at else {
            return;
        };
        if credential.expired(now_secs()) || expires_at - now_secs() > REFRESH_EARLY_SECS {
            return;
        }
        let gate = self.refresh_gate(vendor);
        let _permit = gate.lock().await;
        // 锁内复查：等待期间可能已被并发续期刷新出窗口（或已过期——过期交给
        // 失败路径，不再抢续）。
        let Some(credential) = self.credential(vendor) else {
            return;
        };
        let Some(expires_at) = credential.expires_at else {
            return;
        };
        if credential.expired(now_secs()) || expires_at - now_secs() > REFRESH_EARLY_SECS {
            return;
        }
        let generation = self.generation(vendor);
        let fingerprint = account_fingerprint(vendor, &credential);
        match self
            .refresh_for(vendor, generation, &fingerprint, None)
            .await
        {
            Ok(new_generation) => {
                tracing::info!(vendor = vendor.id(), new_generation, "到期前主动续期完成")
            }
            // 主动续期失败不清凭据（token 在窗口内大概率仍可用）：记日志，
            // 下一次发送在窗口内会再试；真正过期由 ensure_ready 失败路径处理。
            Err(error) => tracing::debug!(
                vendor = vendor.id(),
                %error,
                "到期前主动续期失败，继续使用现有凭据"
            ),
        }
    }

    /// 同 [`Self::ensure_ready_async`]，但续期传输观察执行取消令牌（A05）。
    pub async fn ensure_ready_async_with(
        &self,
        vendor: WebVendor,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        self.ensure_ready_with_cancel(vendor, Some(cancel)).await
    }

    async fn ensure_ready_with_cancel(
        &self,
        vendor: WebVendor,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<()> {
        match self.ensure_ready(vendor) {
            Ok(()) => Ok(()),
            Err(error) => {
                let expired = self
                    .credential(vendor)
                    .map(|credential| credential.expired(now_secs()))
                    .unwrap_or(false);
                if !expired {
                    return Err(error);
                }
                // 无 refresh 接口的厂商（r11-P2：群/多聊共享检查与普通会话同判据）：
                // 已知到期就直接报告，不进续期（refresh 无实现会覆盖原始语义）。
                if !vendor.refreshable() {
                    return Err(error);
                }
                // vendor 级续期 singleflight（2026-12-09）：并发到期只放一个真正
                // 发起续期。等待者拿到闸门后先重查——首个并发续期已成功时这里
                // 直接 Ok，避免重复打上游；首个失败（凭据被清/仍过期）再按原
                // 流程续期一次或报错。闸门是异步锁，持有跨 await，不得在厂商
                // 同步锁内获取。
                let gate = self.refresh_gate(vendor);
                let _permit = gate.lock().await;
                match self.ensure_ready(vendor) {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        let expired = self
                            .credential(vendor)
                            .map(|credential| credential.expired(now_secs()))
                            .unwrap_or(false);
                        if !expired {
                            return Err(error);
                        }
                        let generation_before = self.generation(vendor);
                        let refreshed = match self.credential_snapshot(vendor) {
                            Some((credential, generation)) => {
                                let fingerprint = account_fingerprint(vendor, &credential);
                                self.refresh_for(vendor, generation, &fingerprint, cancel)
                                    .await
                                    .map(|_| ())
                            }
                            None => Err(LlmError::Web {
                                kind: WebErrorKind::AuthExpired,
                                message: format!("{} 尚未登录", vendor.label()),
                            }),
                        };
                        match refreshed {
                            Ok(_) => Ok(()),
                            Err(refresh_error) => {
                                // §21.3：只有**上游明确失效**（AuthExpired/Forbidden）才清除；
                                // 网络/5xx/CAS 冲突（Unavailable）保留凭据。
                                // 且必须仍是「刚才被续期的那一代」：期间换号/重登不得误删。
                                if matches!(
                                    &refresh_error,
                                    LlmError::Web {
                                        kind: WebErrorKind::AuthExpired | WebErrorKind::Forbidden,
                                        ..
                                    }
                                ) && self.generation(vendor) == generation_before
                                {
                                    // 诊断（2026-12-09，不含 token 原文）：用户报告
                                    // 「kimi 一轮对比后全局掉登录」——把清除的原因、
                                    // 代际与原错误落日志，便于区分轮换丢失/端点 401。
                                    tracing::warn!(
                                        vendor = vendor.id(),
                                        %refresh_error,
                                        generation_before,
                                        "续期被上游明确拒绝，清除凭据等待重登"
                                    );
                                    let _ = self
                                        .clear_credential_if(vendor, Some(generation_before))
                                        .await;
                                }
                                Err(refresh_error)
                            }
                        }
                    }
                }
            }
        }
    }
}

fn catalog_key(vendor: WebVendor, fingerprint: &str) -> String {
    format!("web_catalog:v1:{}:{fingerprint}", vendor.id())
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rclaw_llm::web::credential::MemoryWebCredentialStore;
    use std::collections::BTreeMap;

    fn credential(vendor: WebVendor) -> WebCredential {
        let mut fields = BTreeMap::new();
        for field in vendor
            .credential_fields()
            .iter()
            .filter(|field| field.required)
        {
            fields.insert(field.key.to_string(), "x".to_string());
        }
        WebCredential::new(vendor, fields)
    }

    /// 带稳定账号身份的凭据：指纹可算，才允许要求身份相等的路径通过（R15-07）。
    fn credential_with_id(vendor: WebVendor) -> WebCredential {
        let mut credential = credential(vendor);
        credential
            .fields
            .insert("user_id".to_string(), "u-test-1".to_string());
        credential
    }

    /// r3 评审 P2-2 回归（2026-12-05 改造）：持久化目录冷启动载入必须
    /// (a) 忽略旧快照遗留的额外字段（已删除的 `qualification` 是实例——serde
    /// 不设 deny_unknown_fields，旧数据可读），(b) canonical 重算，
    /// (c) 按 canonical 去重（存量重复行冷启动即收敛，选择器不得双选中），
    /// (d) 身份与 KV 键不符的错置快照（正文 vendor 或账号指纹任一不符，
    /// 跨厂商/跨账号串写）整体忽略——不进注册表、回落内置清单。
    #[tokio::test]
    async fn persisted_catalog_restamps_and_checks_identity() {
        let store = Arc::new(MemoryWebCredentialStore::with_persistence(
            CredentialPersistence::Persistent,
        ));
        let models = WebModels::new(store.clone());
        let credential = credential_with_id(WebVendor::Zai);
        models.save_credential(&credential).await.unwrap();
        let fingerprint = account_fingerprint(WebVendor::Zai, &credential);
        assert!(!fingerprint.is_empty());

        let dir = tempfile::TempDir::new().unwrap();
        let session =
            rclaw_store::SessionStore::open(rclaw_store::Layout::new(dir.path())).unwrap();
        // 旧快照形状：手工构造 JSON，携带已删除的 legacy 资格字段 + 重复行
        // （同 vendor_model 两行、canonical 是旧值）。
        let model_json = |id: &str| {
            format!(
                r#"{{"vendor_model":"{id}","canonical":"zai:stale-canonical","label":"legacy","vision":false,"files":false,"thinking_levels":[],"default_thinking":null,"web_search":false,"context_length":1000,"max_tokens":100,"qualification":"experimental"}}"#
            )
        };
        let old_json = format!(
            r#"{{"vendor":"zai-web","account_fingerprint":"{fingerprint}","models":[{a},{b}],"fetched_at":1,"complete":true,"source":"live"}}"#,
            a = model_json("glm-legacy"),
            b = model_json("glm-legacy"),
        );
        let old: serde_json::Value = serde_json::from_str(&old_json).unwrap();
        session
            .journal()
            .kv_set(&catalog_key(WebVendor::Zai, &fingerprint), &old)
            .unwrap();

        // 正常快照：冷启动载入后 legacy 字段被忽略、canonical 重算、重复行去重、live 保持。
        let reloaded = WebModels::new(store.clone()).with_session_store(session.clone());
        let list = reloaded.models(WebVendor::Zai);
        assert_eq!(list.len(), 1);
        assert_eq!(
            list[0].canonical,
            canonical_id(WebVendor::Zai, "glm-legacy"),
        );
        assert!(reloaded.catalog_is_live(WebVendor::Zai));
        // 注册表层断言——不是仅靠展示层指纹过滤兜底。
        {
            let registry = reloaded.catalogs.read().unwrap();
            let snapshot = registry.snapshot(WebVendor::Zai).expect("快照应已载入");
            assert_eq!(snapshot.models.len(), 1);
        }

        // 错置快照（r4 评审 P2-1）：分别构造仅正文账号指纹不符、仅正文 vendor
        // 不符两种串写。守卫应整体忽略——注册表无该厂商快照、展示回落内置清单。
        let mut misplaced_fp = old.clone();
        misplaced_fp["account_fingerprint"] = serde_json::json!("acc-other");
        session
            .journal()
            .kv_set(
                &catalog_key(WebVendor::Zai, &fingerprint),
                &serde_json::to_value(&misplaced_fp).unwrap(),
            )
            .unwrap();
        let reloaded_fp = WebModels::new(store.clone()).with_session_store(session.clone());
        assert!(reloaded_fp
            .models(WebVendor::Zai)
            .iter()
            .all(|model| model.vendor_model != "glm-legacy"));
        assert!(reloaded_fp
            .catalogs
            .read()
            .unwrap()
            .snapshot(WebVendor::Zai)
            .is_none());

        let mut misplaced_vendor = old;
        misplaced_vendor["vendor"] = serde_json::json!(WebVendor::Kimi.id());
        session
            .journal()
            .kv_set(
                &catalog_key(WebVendor::Zai, &fingerprint),
                &serde_json::to_value(&misplaced_vendor).unwrap(),
            )
            .unwrap();
        let reloaded_vendor = WebModels::new(store.clone()).with_session_store(session);
        assert!(reloaded_vendor
            .models(WebVendor::Zai)
            .iter()
            .all(|model| model.vendor_model != "glm-legacy"));
        assert!(reloaded_vendor
            .catalogs
            .read()
            .unwrap()
            .snapshot(WebVendor::Zai)
            .is_none());
    }

    /// 2026-12-05 对审定案回归：MiMo 旧 live 快照发布的 off/low/high 档位是
    /// 假承诺（enableThinking:false 被服务端忽略，模型强制开思考），冷启动
    /// 载入必须清空档位——否则用户设备上旧快照优先，假开关一直显示到下次
    /// 成功刷新。
    #[tokio::test]
    async fn persisted_mimo_catalog_strips_thinking_levels() {
        let store = Arc::new(MemoryWebCredentialStore::with_persistence(
            CredentialPersistence::Persistent,
        ));
        let models = WebModels::new(store.clone());
        let credential = credential_with_id(WebVendor::Mimo);
        models.save_credential(&credential).await.unwrap();
        let fingerprint = account_fingerprint(WebVendor::Mimo, &credential);
        assert!(!fingerprint.is_empty());

        let dir = tempfile::TempDir::new().unwrap();
        let session =
            rclaw_store::SessionStore::open(rclaw_store::Layout::new(dir.path())).unwrap();
        let old = serde_json::json!({
            "vendor": WebVendor::Mimo.id(),
            "account_fingerprint": fingerprint,
            "models": [{
                "vendor_model": "mimo-v2.6-flash",
                "canonical": "stale",
                "label": "legacy",
                "vision": false,
                "files": false,
                "thinking_levels": ["off", "low", "high"],
                "default_thinking": "low",
                "web_search": false,
                "context_length": 131072,
                "max_tokens": 8192
            }],
            "fetched_at": 1,
            "complete": true,
            "source": "live"
        });
        session
            .journal()
            .kv_set(&catalog_key(WebVendor::Mimo, &fingerprint), &old)
            .unwrap();

        let reloaded = WebModels::new(store.clone()).with_session_store(session);
        let list = reloaded.models(WebVendor::Mimo);
        assert_eq!(list.len(), 1);
        assert!(
            list[0].thinking_levels.is_empty(),
            "MiMo 档位必须清空：{:?}",
            list[0].thinking_levels
        );
        assert_eq!(list[0].default_thinking, None);
        // 快照本身仍是 live（只是能力声明被重盖）。
        assert!(reloaded.catalog_is_live(WebVendor::Mimo));
    }

    #[tokio::test]
    async fn persisted_kimi_catalog_strips_thinking_levels() {
        let store = Arc::new(MemoryWebCredentialStore::with_persistence(
            CredentialPersistence::Persistent,
        ));
        let models = WebModels::new(store.clone());
        let credential = credential_with_id(WebVendor::Kimi);
        models.save_credential(&credential).await.unwrap();
        let fingerprint = account_fingerprint(WebVendor::Kimi, &credential);
        assert!(!fingerprint.is_empty());

        let dir = tempfile::TempDir::new().unwrap();
        let session =
            rclaw_store::SessionStore::open(rclaw_store::Layout::new(dir.path())).unwrap();
        let old = serde_json::json!({
            "vendor": WebVendor::Kimi.id(),
            "account_fingerprint": fingerprint,
            "models": [{
                "vendor_model": "k3-agent",
                "canonical": "stale",
                "label": "legacy",
                "vision": false,
                "files": false,
                "thinking_levels": ["low", "high", "max"],
                "default_thinking": "high",
                "web_search": false,
                "context_length": 131072,
                "max_tokens": 8192
            }],
            "fetched_at": 1,
            "complete": true,
            "source": "live"
        });
        session
            .journal()
            .kv_set(&catalog_key(WebVendor::Kimi, &fingerprint), &old)
            .unwrap();

        let reloaded = WebModels::new(store.clone()).with_session_store(session);
        let list = reloaded.models(WebVendor::Kimi);
        assert_eq!(list.len(), 1);
        assert!(
            list[0].thinking_levels.is_empty(),
            "Kimi 档位必须清空：{:?}",
            list[0].thinking_levels
        );
        assert_eq!(list[0].default_thinking, None);
        // 快照本身仍是 live（只是能力声明被重盖）。
        assert!(reloaded.catalog_is_live(WebVendor::Kimi));
    }

    #[tokio::test]
    async fn login_state_and_generation_advance() {
        let store = Arc::new(MemoryWebCredentialStore::with_persistence(
            CredentialPersistence::Persistent,
        ));
        let models = WebModels::new(store);
        assert_eq!(
            models.login_state(WebVendor::DeepSeek),
            LoginState::NeedsLogin
        );
        let before = models.generation(WebVendor::DeepSeek);
        models
            .save_credential(&credential_with_id(WebVendor::DeepSeek))
            .await
            .unwrap();
        assert_eq!(models.login_state(WebVendor::DeepSeek), LoginState::Ready);
        assert!(models.account_fingerprint(WebVendor::DeepSeek).is_some());
        assert!(models.generation(WebVendor::DeepSeek) > before);
    }

    #[tokio::test]
    async fn deepseek_publishes_builtin_directory_after_verified_account_id_is_saved() {
        let dir = tempfile::TempDir::new().unwrap();
        let layout = rclaw_store::Layout::new(dir.path());
        let session = rclaw_store::SessionStore::open(layout).unwrap();
        let models = WebModels::new(Arc::new(MemoryWebCredentialStore::ephemeral()))
            .with_session_store(session.clone());
        let vendor = WebVendor::DeepSeek;
        let mut credential = credential(vendor);
        credential.fields.insert(
            "token".into(),
            "01234567-89ab-4def-8123-456789abcdef".into(),
        );
        models.save_credential(&credential).await.unwrap();
        assert!(models.account_fingerprint(vendor).is_none());
        assert!(matches!(
            models.refresh_catalog(vendor).await,
            Err(LlmError::Web {
                kind: WebErrorKind::Unavailable,
                ..
            })
        ));
        assert!(!models.catalog_is_live(vendor));
        assert!(models.catalogs.read().unwrap().snapshot(vendor).is_none());

        credential
            .fields
            .insert("user_id".into(), "verified-account-a".into());
        models.save_credential(&credential).await.unwrap();
        let fingerprint = models.account_fingerprint(vendor).unwrap();
        // DeepSeek 的固定三档由厂商适配层本地返回，无网络调用。
        assert_eq!(models.refresh_catalog(vendor).await.unwrap(), 3);
        assert!(models.catalog_is_live(vendor));
        assert!(session
            .journal()
            .kv_get(&catalog_key(vendor, &fingerprint))
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn kimi_reads_live_directory_only_for_verified_account_id() {
        let dir = tempfile::TempDir::new().unwrap();
        let layout = rclaw_store::Layout::new(dir.path());
        let session = rclaw_store::SessionStore::open(layout).unwrap();
        let store = Arc::new(MemoryWebCredentialStore::ephemeral());
        let vendor = WebVendor::Kimi;
        let mut credential = credential(vendor);
        let models = WebModels::new(store.clone()).with_session_store(session.clone());
        models.save_credential(&credential).await.unwrap();
        assert!(models.account_fingerprint(vendor).is_none());
        assert!(matches!(
            models.refresh_catalog(vendor).await,
            Err(LlmError::Web {
                kind: WebErrorKind::Unavailable,
                ..
            })
        ));
        assert!(!models.catalog_is_live(vendor));

        // 模拟已成功写入的目录，冷启动走生产读路径，避免请求 Kimi 目录接口。
        credential
            .fields
            .insert("user_id".into(), "verified-account-b".into());
        models.save_credential(&credential).await.unwrap();
        let fingerprint = models.account_fingerprint(vendor).unwrap();
        let snapshot = rclaw_llm::web::catalog::WebCatalogSnapshot {
            vendor: vendor.id().into(),
            account_fingerprint: fingerprint.clone(),
            models: rclaw_llm::web::catalog::builtin_catalog(vendor),
            fetched_at: now_secs(),
            complete: true,
            source: CatalogSource::Live,
        };
        session
            .journal()
            .kv_set(
                &catalog_key(vendor, &fingerprint),
                &serde_json::to_value(&snapshot).unwrap(),
            )
            .unwrap();
        let reloaded = WebModels::new(store).with_session_store(session);
        assert!(reloaded.catalog_is_live(vendor));
        assert_eq!(reloaded.models(vendor), snapshot.models);
    }

    /// R15-07：「凭据已发布」与「可证明账号身份」必须分开——缺稳定身份的凭据
    /// 登录态是 Ready，但一切要求账号身份的门禁都看不到指纹。
    #[tokio::test]
    async fn published_without_identity_is_ready_but_unprovable() {
        let store = Arc::new(MemoryWebCredentialStore::with_persistence(
            CredentialPersistence::Persistent,
        ));
        let models = WebModels::new(store);
        models
            .save_credential(&credential(WebVendor::DeepSeek))
            .await
            .unwrap();
        assert_eq!(models.login_state(WebVendor::DeepSeek), LoginState::Ready);
        assert!(models.account_fingerprint(WebVendor::DeepSeek).is_none());
        // 清除后两者一起消失。
        models.clear_credential(WebVendor::DeepSeek).await.unwrap();
        assert_eq!(
            models.login_state(WebVendor::DeepSeek),
            LoginState::NeedsLogin
        );
    }

    #[tokio::test]
    async fn lease_is_revoked_by_generation_change() {
        let store = Arc::new(MemoryWebCredentialStore::with_persistence(
            CredentialPersistence::Persistent,
        ));
        let models = WebModels::new(store);
        models
            .save_credential(&credential(WebVendor::Kimi))
            .await
            .unwrap();
        let generation = models.generation(WebVendor::Kimi);
        let lease = models.admit(WebVendor::Kimi, generation).unwrap();
        assert!(lease.check());
        // 轮换会撤销旧代：先释放本次占用，保存才能等到 active==0。
        drop(lease);
        models
            .save_credential(&credential(WebVendor::Kimi))
            .await
            .unwrap();
        // 旧代 lease 已撤销，且无法再按旧代准入。
        assert!(models.admit(WebVendor::Kimi, generation).is_none());
    }

    #[tokio::test]
    async fn captcha_resolution_validates_identity() {
        let store = Arc::new(MemoryWebCredentialStore::with_persistence(
            CredentialPersistence::Persistent,
        ));
        let models = WebModels::new(store);
        models
            .save_credential(&credential_with_id(WebVendor::Zai))
            .await
            .unwrap();
        let (snapshot_credential, generation) = models.credential_snapshot(WebVendor::Zai).unwrap();
        let fingerprint = account_fingerprint(WebVendor::Zai, &snapshot_credential);
        let (prompt_id, _generation, receiver) =
            models.park_captcha("send-1", WebVendor::Zai, fingerprint, generation);
        assert!(models.resolve_captcha(&prompt_id, CaptchaResolution::Completed("t".into())));
        assert_eq!(
            receiver.await.unwrap(),
            CaptchaResolution::Completed("t".into())
        );
        // 重复回调丢弃。
        assert!(!models.resolve_captcha(&prompt_id, CaptchaResolution::Cancelled));

        // 缺稳定身份的凭据无法证明「还是同一个账号」：同样的完成帧必须被降级。
        models.clear_credential(WebVendor::Zai).await.unwrap();
        models
            .save_credential(&credential(WebVendor::Zai))
            .await
            .unwrap();
        let (_, generation) = models.credential_snapshot(WebVendor::Zai).unwrap();
        let (prompt_id, _generation, receiver) =
            models.park_captcha("send-2", WebVendor::Zai, String::new(), generation);
        assert!(!models.resolve_captcha(&prompt_id, CaptchaResolution::Completed("t".into())));
        assert_eq!(receiver.await.unwrap(), CaptchaResolution::Failed);
    }

    #[test]
    fn models_fall_back_to_builtin_without_live_catalog() {
        let store = Arc::new(MemoryWebCredentialStore::ephemeral());
        let models = WebModels::new(store);
        let list = models.models(WebVendor::Kimi);
        assert!(!list.is_empty());
        assert!(!models.catalog_is_live(WebVendor::Kimi));
    }

    /// app 手机号账号凭据（方案 B）：到期秒由调用方给定（`expired()` 只看
    /// `expires_at`）；`refresh` 决定是否带 refresh token。
    fn phone_credential(expires_at: i64, refresh: bool) -> WebCredential {
        let mut fields = BTreeMap::new();
        fields.insert("access_token".to_string(), "a.b.c".to_string());
        fields.insert(
            "device_id".to_string(),
            "DEVICE0123456789ABCDEF".to_string(),
        );
        fields.insert(
            "user_id".to_string(),
            "6650f0a1b2c3d4e5f6a7b8c9".to_string(),
        );
        fields.insert(
            "login_source".to_string(),
            rclaw_llm::web::vendors::glm::GLM_PHONE_LOGIN_SOURCE.to_string(),
        );
        if refresh {
            fields.insert("refresh_token".to_string(), "rt-test".to_string());
        }
        let mut credential = WebCredential::new(WebVendor::Glm, fields);
        credential.expires_at = Some(expires_at);
        credential
    }

    /// r2-P1-a 回归：目录**写侧**材料与读侧 chat_catalog_key 同判据——
    /// 旧 web 凭据与过期无 refresh 的手机凭据都走固定游客键（此前
    /// Some(credential) 一律按账号键落盘：游客目录写进旧账号键读不到；
    /// 过期无 refresh 拿过期令牌请求目录、连游客刷新都不发起）。验证两个
    /// 产物：用于请求的凭据 + 落盘键。
    #[test]
    fn catalog_refresh_material_splits_guest_fallback_states() {
        let vendor = WebVendor::Glm;

        // 可用手机凭据：账号键 + 同一份凭据透传。
        let (credential, key) = WebModels::catalog_refresh_material(
            vendor,
            Some(phone_credential(now_secs() + 3600, true)),
        )
        .unwrap();
        assert!(key != "glm-guest" && !key.is_empty());
        assert!(rclaw_llm::web::vendors::glm::is_phone_credential(
            &credential
        ));

        // 过期无 refresh：游客键 + 合成空凭据（glm.rs 按游客 token 拉取）。
        let (credential, key) = WebModels::catalog_refresh_material(
            vendor,
            Some(phone_credential(now_secs() - 10, false)),
        )
        .unwrap();
        assert_eq!(key, "glm-guest");
        assert!(credential.fields.is_empty());

        // 旧 web 凭据：游客键（修复前会落进旧账号键）。
        let (_, key) =
            WebModels::catalog_refresh_material(vendor, Some(credential_with_id(vendor))).unwrap();
        assert_eq!(key, "glm-guest");

        // 无凭据：Glm 游客可拉；非 Glm 返回 None（AuthExpired 路径）。
        let (_, key) = WebModels::catalog_refresh_material(vendor, None).unwrap();
        assert_eq!(key, "glm-guest");
        assert!(WebModels::catalog_refresh_material(WebVendor::Zai, None).is_none());

        // 非 Glm 有凭据照旧账号键。
        let (_, key) = WebModels::catalog_refresh_material(
            WebVendor::Zai,
            Some(credential_with_id(WebVendor::Zai)),
        )
        .unwrap();
        assert!(key != "glm-guest" && !key.is_empty());
    }

    /// 方案 B：外发票面指纹按厂商分流——Glm 走聊天身份（游客=
    /// `glm-guest:<id>`），其余厂商必须是账号指纹（与租约同源）。游客分流
    /// 只对 Glm 成立，不能把其它厂商的票面指纹连带改成游客值。
    #[test]
    fn send_identity_fingerprint_splits_by_vendor() {
        let vendor = WebVendor::Zai;
        let credential = credential_with_id(vendor);
        let account = account_fingerprint(vendor, &credential);
        assert!(!account.is_empty());
        assert_eq!(
            WebModels::send_identity_fingerprint(vendor, &credential),
            account
        );

        let guest = rclaw_llm::WebCredential::new(WebVendor::Glm, BTreeMap::new());
        let guest_fingerprint = WebModels::send_identity_fingerprint(WebVendor::Glm, &guest);
        assert!(guest_fingerprint.starts_with("glm-guest:"));
        let phone = phone_credential(now_secs() + 3600, true);
        assert_eq!(
            WebModels::send_identity_fingerprint(WebVendor::Glm, &phone),
            account_fingerprint(WebVendor::Glm, &phone)
        );
    }

    /// 方案 B：普通会话聊天身份分流——无凭据/旧 web 凭据/过期且无 refresh 的
    /// 手机凭据一律游客（空凭据占位，可签票可准入，票面/租约/复核同源）；
    /// 有效或可续期的手机账号才是账号身份。
    #[tokio::test]
    async fn chat_identity_splits_guest_and_app_account() {
        let store = Arc::new(MemoryWebCredentialStore::with_persistence(
            CredentialPersistence::Persistent,
        ));
        let models = WebModels::new(store);
        let vendor = WebVendor::Glm;

        // 无凭据：游客可签票、可准入，三处指纹同源。
        let (guest, _) = models.chat_credential_snapshot(vendor).unwrap();
        assert!(guest.fields.is_empty());
        assert!(!models.has_app_account(vendor));
        assert_eq!(
            models.chat_catalog_key(vendor).as_deref(),
            Some("glm-guest")
        );
        let guest_fingerprint = models
            .with_chat_credential_gate(vendor, |published| published.fingerprint.clone())
            .unwrap();
        assert!(guest_fingerprint.starts_with("glm-guest:"));
        // 外发预览/确认与运行时授权复核都从**轮首快照**重算指纹：必须与闸门
        // 同源（游客快照是空凭据，`account_fingerprint` 会得到空串——真机
        // 「首次发送需要确认」死循环的根因）。
        assert_eq!(
            WebModels::send_identity_fingerprint(vendor, &guest),
            guest_fingerprint
        );
        let model = models.models(vendor)[0].clone();
        let (_provider, lease) = models
            .chat_provider_at_generation(&model, models.generation(vendor), None, false, None)
            .unwrap();
        assert_eq!(lease.fingerprint(), guest_fingerprint);
        drop(lease);
        assert_eq!(
            models.chat_send_fingerprint(vendor).as_deref(),
            Some(guest_fingerprint.as_str())
        );
        // 无凭据不等于账号：要求身份的门禁照旧看不到指纹。
        assert!(models.account_fingerprint(vendor).is_none());

        // 旧 web 凭据：登录态 Ready，但聊天仍按游客（不算 app 账号）。
        models
            .save_credential(&credential_with_id(vendor))
            .await
            .unwrap();
        assert_eq!(models.login_state(vendor), LoginState::Ready);
        assert!(!models.has_app_account(vendor));
        assert_eq!(
            models.chat_catalog_key(vendor).as_deref(),
            Some("glm-guest")
        );
        let (legacy, _) = models.chat_credential_snapshot(vendor).unwrap();
        let legacy_fingerprint = models.chat_send_fingerprint(vendor).unwrap();
        assert!(legacy_fingerprint.starts_with("glm-guest:"));
        assert_eq!(
            WebModels::send_identity_fingerprint(vendor, &legacy),
            legacy_fingerprint
        );

        // 有效手机账号：账号身份，目录键回到账号指纹。
        let phone = phone_credential(now_secs() + 3600, true);
        models.save_credential(&phone).await.unwrap();
        let account = account_fingerprint(vendor, &phone);
        assert!(!account.is_empty());
        assert!(models.has_app_account(vendor));
        assert_eq!(
            models.chat_catalog_key(vendor).as_deref(),
            Some(account.as_str())
        );
        assert_eq!(
            models.chat_send_fingerprint(vendor).as_deref(),
            Some(account.as_str())
        );
        let (account_snapshot, _) = models.chat_credential_snapshot(vendor).unwrap();
        assert_eq!(
            WebModels::send_identity_fingerprint(vendor, &account_snapshot),
            account
        );
        assert!(models.ensure_ready(vendor).is_ok());

        // 已知过期且无 refresh：回落游客（凭据仍在，可清除）。
        models
            .save_credential(&phone_credential(now_secs() - 60, false))
            .await
            .unwrap();
        assert!(!models.has_app_account(vendor));
        assert_eq!(
            models.chat_catalog_key(vendor).as_deref(),
            Some("glm-guest")
        );
        assert!(models
            .chat_send_fingerprint(vendor)
            .unwrap()
            .starts_with("glm-guest:"));

        // 已知过期但持有 refresh：仍按账号走续期链路（r1-P0-4）。
        models
            .save_credential(&phone_credential(now_secs() - 60, true))
            .await
            .unwrap();
        assert!(models.has_app_account(vendor));
        assert!(matches!(
            models.ensure_ready(vendor).unwrap_err(),
            LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                ..
            }
        ));
    }
}
