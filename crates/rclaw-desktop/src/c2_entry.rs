//! C2 入口隔离（阶段 0）：发布包里唯一的主窗口 + 只可能是打包资产的入口文档。
//!
//! 信任边界是发布包本身（二进制 + 内嵌 `ui/dist`）。远端内容从不进入这个 WebView：
//! 网页模型登录在独立 Chromium / `:weblogin` 进程里，外链走系统浏览器，所以这里
//! 不需要逐请求的文档密码学证明，只需要保证：
//! - 配置里没有预建窗口（唯一窗口由 `setup` 创建，才能装 `on_navigation`）；
//! - 入口文档只能是打包资产（导航白名单）；
//! - 发布构建、平台开放、CSP、宿主就绪全部成立时，22 个敏感 IPC 才放行。
//!
//! 任何一项无法证明一律按 unsupported 拒绝，且在首次持久副作用之前拒绝。

use std::sync::atomic::{AtomicBool, Ordering};

use tauri::Emitter;
use tauri::Manager;

use crate::c2_guard;

// 构建期 `build.rs` 写入的生效配置事实（与 `Context::config()` 比对）。
include!(concat!(env!("OUT_DIR"), "/c2_config_facts.rs"));

/// 发布产物必须带 custom-protocol（R4 P2-03）：`tauri::is_dev()` 是编译期常量，
/// 用常量断言覆盖所有 Cargo 版本与自定义 profile；`validate_context` 仍保留运行期
/// 复核。debug 构建（debug_assertions 开启）不触发。
#[cfg(not(debug_assertions))]
const _: () = assert!(
    !tauri::is_dev(),
    "release 构建必须启用 --features tauri/custom-protocol"
);

/// 唯一主窗口 label。
pub const MAIN_LABEL: &str = "main";

/// 阶段位：0 全关 / 1 Windows / 2 Windows+Android。
///
/// 阶段 0 只落地门禁与守卫，不打开任何平台；阶段 1 改成 1 只开 Windows；
/// 阶段 2 改成 2。macOS/Linux 无论哪个阶段都拒绝（平台映射里没有它们）。
pub const C2_STAGE: u8 = 2;

/// `setup` 成功创建唯一主窗口后置位。守卫只认宿主自己建出来的窗口。
static MAIN_CREATED: AtomicBool = AtomicBool::new(false);

/// 配置异常（预建窗/资产缺失/CSP 不符等）。启动时同步退出；此位是运行期兜底，
/// 一旦置位守卫永久拒绝。
static CONFIG_ANOMALY: AtomicBool = AtomicBool::new(false);

/// 宿主代次状态（§4.2/§8.16/§8.21）：就绪**按当前 Activity 代次**成立，不再是
/// 进程级布尔。Activity 每次创建都登记新代次（旧代销毁只撤销自己），页面导航开始
/// 即撤下就绪，只有「本代 WebView 完成入口文档加载 + Rust 主窗已建 + GUI 已采用
/// 共享 runtime」三者齐备才放行。
#[derive(Default)]
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) struct HostState {
    /// 当前 Activity 代次（0 = 尚未登记，进程内无 GUI 预期）。
    pub(crate) current: u64,
    pub(crate) activity_alive: bool,
    pub(crate) window_created: bool,
    /// 当前 Rust 主窗属于哪一代（0 = 无窗口/未登记）。
    pub(crate) window_generation: u64,
    /// 本代主窗的 JNI 绑定已被一次 MainPipe 往返证实：回调携带的 Activity 与
    /// WebView 均为非空对象，且 WebView 与 `ANDROID_WEBVIEW` 登记的实例同一
    /// （R17 P0-01）。建窗成功本身不算数——旧 Activity 的 wry `OnDestroy` 可能
    /// 仍排在管道里，会以固定 id `main` 注销新注册的处理器。
    window_pipe_ok: bool,
    page_ready: bool,
    gui_adopted: bool,
    /// 共享 runtime 被 GUI 采用的代次（进程级采用事实 + 本代绑定；R17 P1-01）。
    gui_adopted_generation: u64,
    /// 打包入口文档已通过**同源脚本握手**确认（前端成功执行并调用
    /// `c2_entry_ready`）：它证明当前文档不是加载失败页/旧实例残留（R15 P1-01）。
    doc_confirmed: bool,
    /// 普通 finish() 后等待新 Activity 重建主窗（与窗口归属在同一把锁内）。
    recreate_pending: bool,
    recreate_generation: u64,
    /// 重建已判定失败：本代入口保持关闭，直到下一次 Activity 登记。
    recreate_failed: bool,
    /// 本代绑定复核计划是否已交给执行器（同一代只消费一次；R18 P0-01）。
    /// 计划可由「Activity 已登记」或「主窗已提交」任一事实触发，执行器必须先装好。
    binding_check_started: bool,
    /// 入口文档代次：每次 Activity 登记与每次导航开始自增。Windows 的准入代次
    /// 用它（重投随文档撤销推进），Android 的文档握手也用它做同一提交内复核
    ///（R18 P1-01/P1-02）。
    pub(crate) doc_epoch: u64,
    /// 现有 Rust 主窗是由哪个 Activity 代次创建的（配置重建被后续代接管时不变；
    /// 重建屏障要等这个代次的 Java onDestroy 回执，R26 P0）。
    window_owner_generation: u64,
    /// 最近一次**验证过绑定**的代次（配置接管后更新；R27 P0：屏障要等实际
    /// 持有该窗的 Activity 退出，而不是创建代）。
    window_bound_generation: u64,
    /// 当前窗口被哪个代次的非配置退出判定待销毁（0 = 无）。
    window_condemned_generation: u64,
    /// 有一个 `.build()` 已开始但尚未提交/收尾：期间新代不得接管任何可见窗口。
    uncommitted_build: bool,
    /// 绑定复核计划令牌：每次启动新计划自增；旧任务的放弃/失败/完成写入
    /// 必须带同一令牌才生效（R27 P1）。
    pub(crate) plan_nonce: u64,
    /// 本次重建必须等待其 Java 销毁回执的代次（0 = 无需等待）。
    barrier_wait_generation: u64,
    /// 现有窗口已判定待销毁（销毁已决定/已投递）：新代不得把它当配置重建复用
    ///（R24 P0）。
    pub(crate) window_condemned: bool,
    /// 有一次销毁未确认的窗口（所属计划代次；0 = 无）。新代不得复用可见窗口
    ///（R26 P1）；只有新窗口成功提交或窗口确认消失才清除。
    destroy_unconfirmed_generation: u64,
    /// 当前入口主窗的标签（每次成功提交写入）。每次建窗尝试用唯一标签：Tauri
    /// 在运行时建窗失败时仍会发布 detached 句柄并占用该标签，固定 `main` 会
    /// 被一次伪成功永久占用（R31 P1）。空 = 尚未成功提交过。
    pub(crate) main_label: String,
    /// 本代是否由系统配置重建（旋转/字体）续接而来：只有这种续接允许把 setup
    /// 首窗改交给新代（R31 P1）。
    config_rebuild: bool,
    /// 本代 Activity 已完成 Tao/wry 登记（`host_activity_ready`，super.onCreate
    /// 返回后）：执行器/屏障只认已登记代次，避免拿旧代理提前通过（R32 P1）。
    activity_registered_generation: u64,
    /// 系统正在做配置重建、下一代 Activity 即将登记（`end(false)` 到下一次
    /// `begin` 的续接空档）：准入在此期间保留重投候选（R32 P1）。
    expect_config_continuation: bool,
    /// 等待从 Tauri 管理表真正注销的旧入口标签（已提交窗口，或探针确认被
    /// 运行时接受的晚到窗口）。未提交且从未创建实例的标签不进来。
    destroy_labels: Vec<String>,
    /// 正在构建、尚未提交的候选入口标签（与主标签在同一把锁内读写，
    /// 页面事件检查不会跨提交读到撕裂状态；R33 P1）。候选身份绑定本代与
    /// 计划 nonce：计划失效后候选不再被页面事件接受（R34 P1）。
    pub(crate) pending_label: String,
    pub(crate) pending_generation: u64,
    pub(crate) pending_nonce: u64,
    /// 本代已补做过一次入口加载（首航事件丢失的恢复；每代最多一次）。
    entry_reload_done: bool,
    /// 本代是否已收到任何页面进展（Started/Finished）：用于区分慢首航与
    /// 完全丢失回调，避免重载仍在推进的页面（R37 P1）。
    entry_page_progress: bool,
    /// 配置续接空档中保留给下一代接管的运行时窗口标签（空 = 无）。
    retained_label: String,
}

static HOST: std::sync::Mutex<HostState> = std::sync::Mutex::new(HostState {
    current: 0,
    activity_alive: false,
    window_created: false,
    window_generation: 0,
    window_pipe_ok: false,
    page_ready: false,
    gui_adopted: false,
    gui_adopted_generation: 0,
    doc_confirmed: false,
    recreate_pending: false,
    recreate_generation: 0,
    recreate_failed: false,
    binding_check_started: false,
    doc_epoch: 0,
    window_owner_generation: 0,
    window_bound_generation: 0,
    window_condemned_generation: 0,
    uncommitted_build: false,
    plan_nonce: 0,
    barrier_wait_generation: 0,
    window_condemned: false,
    destroy_unconfirmed_generation: 0,
    main_label: String::new(),
    config_rebuild: false,
    activity_registered_generation: 0,
    expect_config_continuation: false,
    destroy_labels: Vec::new(),
    pending_label: String::new(),
    pending_generation: 0,
    pending_nonce: 0,
    entry_reload_done: false,
    entry_page_progress: false,
    retained_label: String::new(),
});

/// 进程级「GUI 已采用共享 runtime」事实：Activity 重建不重跑装配，新代沿用该
/// 事实，但代次绑定由 `gui_adopted_generation` 记录（R17 P1-01）。
static GUI_ADOPTED: AtomicBool = AtomicBool::new(false);

/// 本进程是否曾经成功提交过主窗归属：新 Activity 登记时若内存里没有窗口，
/// 区分「首次 setup 还没跑」与「上一代建过窗、现在丢了」——后者要按
/// 「无窗待重建」恢复（R18 P0-01）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
static WINDOW_EVER: AtomicBool = AtomicBool::new(false);

/// 应用侧「main 窗口仍存在/可能仍存在」的事实（建窗提交置位，finishing 退出
/// 清除）。`begin` 只读这个原子，**不在 Java Looper 上查询 Tauri 管理表**
///（R30 P1：管理表锁与 MainPipe/Java Looper 会形成等待环）。实际标签注销由
/// 执行器在后台核对。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
static WINDOW_PRESENT_APP: AtomicBool = AtomicBool::new(false);

/// setup 冷启动建窗遇生命周期换代：交接给之后登记的新代重建（R30 P1）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
static COLD_BUILD_HANDOFF: AtomicBool = AtomicBool::new(false);

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn host_state() -> std::sync::MutexGuard<'static, HostState> {
    HOST.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// web_commands 的受信文档读写需要与 HOST 身份核验同一临界区（固定锁序
/// HOST → TRUSTED_DOC；R35 P1）。
pub(crate) fn host_guard() -> std::sync::MutexGuard<'static, HostState> {
    host_state()
}

/// 已提交入口窗口标签（调用方已持 HOST）；桌面只要求窗口已创建。
pub(crate) fn entry_window_label_locked(state: &HostState) -> Option<String> {
    if !cfg!(target_os = "android") {
        return state.window_created.then(|| state.main_label.clone());
    }
    if state.activity_alive
        && state.window_created
        && state.window_generation == state.current
        && !state.window_condemned
    {
        Some(state.main_label.clone())
    } else {
        None
    }
}

/// Android 当前代 WebView 的 JNI 全局引用（创建回调登记；页面完成时做对象身份比较）。
#[cfg(target_os = "android")]
static ANDROID_WEBVIEW: std::sync::Mutex<Option<(u64, jni::objects::GlobalRef)>> =
    std::sync::Mutex::new(None);

/// 标记「有一次销毁未确认」（绑定到计划代次；新代已提交窗口时丢弃过期回执，
/// R26 P1）。返回 true = 记录已写入。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_mark_destroy_unconfirmed(generation: u64, plan_nonce: u64) -> bool {
    let mut state = host_state();
    // 只允许仍持有该计划的构建记账（R30/R32 P1）：nonce 已作废的旧任务不得写标记。
    if state.plan_nonce != plan_nonce {
        return false;
    }
    // 新代已经提交了另一扇窗口：旧失败不再影响它。
    if state.window_generation != 0 && state.window_generation != generation {
        return false;
    }
    if state.destroy_unconfirmed_generation == 0
        || generation > state.destroy_unconfirmed_generation
    {
        state.destroy_unconfirmed_generation = generation;
    }
    true
}

/// 最近一个完成 Java `onDestroy` 的 Activity 代次（R24 P0）：由 MainActivity 在
/// `super.onDestroy()` 返回后经 JNI 上报。wry 在该返回前已把旧 Activity 的
/// `OnDestroy` 清理消息同步入 MainPipe，所以屏障可以据此证明清理已入队。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
static JAVA_DESTROYED: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());

/// MainActivity.onDestroy 在 `super.onDestroy()` 返回后调用（JNI 导出）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn host_activity_java_destroyed(generation: u64) {
    if let Ok(mut list) = JAVA_DESTROYED.lock() {
        if !list.contains(&generation) {
            // 不淘汰：等待目标可能引用很久以前的代次（配置销毁也占位），
            // 容量淘汰会让屏障永远等不到（R29 P2）。
            list.push(generation);
        }
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn java_destroyed(generation: u64) -> bool {
    JAVA_DESTROYED
        .lock()
        .map(|list| list.contains(&generation))
        .unwrap_or(false)
}

/// 登记一个新的 Activity 代次（Activity.onCreate 在拉起服务/`super.onCreate` 之前调用）。
/// 返回代次 token，销毁时用它撤销自己（新代已登记时旧代的 end 被忽略）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn host_activity_begin(config_rebuild: bool) -> u64 {
    let generation = NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    // 上一实际持有 main WebView 的 Activity 代次（onWebViewCreate 登记，早于
    // 绑定验证）：普通重开要等它的 Java 销毁回执（R28 P0）。
    #[cfg(target_os = "android")]
    let previous_holder = ANDROID_WEBVIEW
        .lock()
        .ok()
        .and_then(|slot| slot.as_ref().map(|(registered, _)| *registered))
        .unwrap_or(0);
    #[cfg(not(target_os = "android"))]
    let previous_holder = 0u64;
    // Java Looper 上不查询 Tauri 管理表（R30 P1）：用 apply 侧窗口事实。
    let mut state = host_state();
    let window_present = WINDOW_PRESENT_APP.load(Ordering::SeqCst);
    let unconfirmed = state.destroy_unconfirmed_generation != 0;
    let uncommitted = state.uncommitted_build;
    // setup 交接过的冷启动按普通重开处理（否则会再次等 setup 建窗）。
    let cold_start =
        !WINDOW_EVER.load(Ordering::SeqCst) && !COLD_BUILD_HANDOFF.load(Ordering::SeqCst);
    // 只有配置重建/冷启动才考虑复用已有窗口；普通打开/重开一律重建
    //（R28 P0：不再用「标签仍可见」推断上一代是否已退出）。
    let adopt_window = window_present
        && !unconfirmed
        && !uncommitted
        && !state.window_condemned
        && (config_rebuild || cold_start);
    state.current = generation;
    state.activity_alive = true;
    state.config_rebuild = config_rebuild;
    state.activity_registered_generation = 0;
    state.expect_config_continuation = false;
    state.doc_epoch = state.doc_epoch.wrapping_add(1);
    // 新代从「未加载」开始：旧代的页面完成事实绝不沿用。Rust 主窗若在本进程
    // 已由 `setup` 建出，Tao 会保留它（配置重建），但 Activity/WebView 是新的，
    // 绑定必须重新核对——`window_pipe_ok` 清零，等本代 MainPipe 往返证实。
    state.window_created = adopt_window;
    state.window_generation = if adopt_window { generation } else { 0 };
    state.window_pipe_ok = false;
    state.page_ready = false;
    state.doc_confirmed = false;
    state.binding_check_started = false;
    state.recreate_generation = 0;
    state.recreate_failed = false;
    state.entry_reload_done = false;
    state.entry_page_progress = false;
    if adopt_window {
        state.recreate_pending = false;
        state.barrier_wait_generation = 0;
        if !state.retained_label.is_empty() {
            state.main_label = std::mem::take(&mut state.retained_label);
        }
        // 接管已存在窗口（含空档保留的首窗）即视为宿主已创建入口。
        MAIN_CREATED.store(true, Ordering::SeqCst);
    } else if cold_start && !window_present {
        // 冷启动：没有已提交窗口，但快速换代可能已有退役实例的销毁回执要等
        //（R33 P1：不能把 previous_holder / 上代 condemned 目标清零）。
        state.recreate_pending = false;
        state.barrier_wait_generation = if previous_holder != 0 {
            previous_holder
        } else if state.window_condemned_generation != 0 {
            state.window_condemned_generation
        } else {
            0
        };
        if state.barrier_wait_generation == generation {
            state.barrier_wait_generation = 0;
        }
    } else {
        // 普通重开/配置重建丢窗：等旧实际持有者退出后重建。
        state.recreate_pending = true;
        if window_present {
            state.window_condemned = true;
        }
        state.barrier_wait_generation = if previous_holder != 0 {
            previous_holder
        } else if state.window_condemned_generation != 0 {
            state.window_condemned_generation
        } else if state.window_bound_generation != 0 {
            state.window_bound_generation
        } else {
            state.window_owner_generation
        };
        // 当前代自己不会给自己发销毁回执：等待目标不能是当前代（R32 P1）。
        if state.barrier_wait_generation == generation {
            state.barrier_wait_generation = 0;
        }
        if !state.retained_label.is_empty() {
            let retained = std::mem::take(&mut state.retained_label);
            note_destroy_label_locked(&mut state, &retained);
        }
        if window_present {
            let label = state.main_label.clone();
            note_destroy_label_locked(&mut state, &label);
        }
    }
    if !window_present && !state.uncommitted_build {
        // 只有确认没有在建的未提交窗口时才清残留记录。
        state.window_condemned = false;
        state.window_condemned_generation = 0;
        state.destroy_unconfirmed_generation = 0;
    }
    // 共享 runtime 的采用是进程级事实：新代重新盖上自己的代次戳，文档仍必须
    // 重新握手（token/page_ready 已清零）。
    state.gui_adopted = GUI_ADOPTED.load(Ordering::SeqCst);
    state.gui_adopted_generation = if state.gui_adopted { generation } else { 0 };
    generation
}

/// 撤销某个 Activity 代次（只撤销自己；新代不受旧代晚到的 onDestroy 影响）。
/// `finishing` = 普通 finish()（会销毁 Rust 主窗，需要同进程重开）；配置重建为 false。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn host_activity_end(generation: u64, finishing: bool) {
    let mut state = host_state();
    // 迟到的非配置退出：记录「这个代次创建的窗口已退出」。若当前代已经接管了
    // 同一扇窗，必须立刻转为重建（那扇窗马上会被 Tao 移除，R26 P0）。
    if finishing
        && state.window_created
        && (state.window_owner_generation == generation
            || state.window_bound_generation == generation)
    {
        state.window_condemned = true;
        state.window_condemned_generation = generation;
        if state.current != generation && state.window_generation == state.current {
            // 旧代退出会连带移除它创建的窗口：先按实际标签记账，等待真实
            // 注销后再交接（R32/R33 P1）。
            let label = state.main_label.clone();
            note_destroy_label_locked(&mut state, &label);
            state.window_created = false;
            state.window_generation = 0;
            state.window_pipe_ok = false;
            state.recreate_pending = true;
            state.recreate_generation = state.current;
            state.binding_check_started = false;
            state.barrier_wait_generation = generation;
            // 同一临界区作废旧计划（R29 P1）：旧复用任务不得在 start 之前
            // 用旧 nonce 清掉新计划。
            state.plan_nonce = state.plan_nonce.wrapping_add(1);
            state.binding_check_started = false;
            let current = state.current;
            drop(state);
            host_start_binding_check(current, true);
            return;
        }
    }
    if state.current != generation {
        return;
    }
    state.activity_alive = false;
    if state.activity_registered_generation == generation {
        state.activity_registered_generation = 0;
    }
    state.expect_config_continuation = !finishing;
    // 会话内可能仍有真实窗口：即使归属位已被失败路径清掉（配置复用绑定失败），
    // 普通退出也必须留下注销证明（R34 P1）。
    if finishing && (state.window_created || WINDOW_PRESENT_APP.load(Ordering::SeqCst)) {
        let label = state.main_label.clone();
        note_destroy_label_locked(&mut state, &label);
    }
    state.doc_epoch = state.doc_epoch.wrapping_add(1);
    state.window_created = false;
    state.window_generation = 0;
    state.window_pipe_ok = false;
    state.page_ready = false;
    state.doc_confirmed = false;
    state.binding_check_started = false;
    // 退出代次的计划在同一临界区作废：退出后在途任务的失败/完成不得再写
    // 本代状态（R33 P1：配置续接空档不能被旧任务改成 Closed）。
    state.plan_nonce = state.plan_nonce.wrapping_add(1);
    if finishing {
        // 旧 Rust 主窗会被 Tao/wry 移除：重建前所有入口事实都不成立。标记待
        // 销毁，保证快速重开的新代不会在标签移除前把它当配置重建复用（R25 P0）。
        // 普通退出不写 pending：新代 begin 会自己建立重建计划；没有新代时
        // 准入可立即按「无 GUI 预期」收口（R32 P1）。
        state.window_condemned = true;
        state.window_condemned_generation = generation;
        state.barrier_wait_generation = generation;
        state.recreate_pending = false;
        state.recreate_generation = 0;
    }
    drop(state);
    if finishing {
        MAIN_CREATED.store(false, Ordering::SeqCst);
        WINDOW_PRESENT_APP.store(false, Ordering::SeqCst);
    }
    #[cfg(target_os = "android")]
    if let Ok(mut slot) = ANDROID_WEBVIEW.lock() {
        if slot.as_ref().is_some_and(|(gen, _)| *gen == generation) {
            slot.take();
        }
    }
    notify_entry_ready();
}

/// 新 Activity 完成 Tao/wry 登记（`super.onCreate` 返回后，由 Kotlin 主线程 post
/// 调用）。普通 finish() 后的重开在这里提交唯一建窗函数；配置重建只做本代绑定
/// 复核（Rust 主窗由 Tao 保留）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn host_activity_ready(generation: u64) {
    let rebuild = {
        let mut state = host_state();
        if state.current != generation || !state.activity_alive {
            return;
        }
        // Tao/wry 已完成本代登记：执行器/屏障从此刻起才允许启动（R32 P1）。
        state.activity_registered_generation = generation;
        if state.recreate_pending {
            true
        } else if state.window_created {
            // 配置重建：沿用现有 Rust 主窗，但要重新确认本代 Activity/WebView
            // 绑定（旧 Java 对象已销毁，页面事实已清零）。
            false
        } else {
            return;
        }
    };
    // 「Activity 已登记」是复核计划的两个触发事实之一；另一个是「主窗已提交」
    //（见 host_window_created_for）。同一个计划只会被消费一次，先到者执行。
    host_start_binding_check(generation, rebuild);
}

/// 尝试把本代绑定复核计划交给执行器。返回 true = 本次由调用方启动。
/// 执行器未安装时不消费计划（等主窗提交侧的触发），保证「先装执行器再提交事实」
/// 的顺序（R18 P0-01）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_start_binding_check(generation: u64, rebuild: bool) -> bool {
    let Some(run) = RECREATE_MAIN.get() else {
        return false;
    };
    {
        let mut state = host_state();
        if state.current != generation || !state.activity_alive {
            return false;
        }
        // 只有完成 Tao/wry 登记的代次才能启动执行器（旧代理会让屏障假通过，
        // 建窗也可能落到旧 Activity 上；R32 P1）。
        if state.activity_registered_generation != generation {
            return false;
        }
        let plan_ok = if rebuild {
            state.recreate_pending
        } else {
            state.window_created
        };
        if !plan_ok || state.binding_check_started {
            return false;
        }
        state.plan_nonce = state.plan_nonce.wrapping_add(1);
        let nonce = state.plan_nonce;
        state.binding_check_started = true;
        if rebuild {
            state.recreate_generation = generation;
        }
        // 令牌随任务参数交付（R28 P1）：不依赖执行器启动时再读取当前值。
        drop(state);
        run(generation, rebuild, nonce);
        true
    }
}

/// 计划身份 + 计划的窗口事实都必须仍有效（R28 P1：任务发起的提交/验证/回退/
/// 销毁都要复核自己持有的计划令牌）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_plan_valid(generation: u64, rebuild: bool, plan_nonce: u64) -> bool {
    let state = host_state();
    state.plan_nonce == plan_nonce
        && state.current == generation
        && state.activity_alive
        && state.activity_registered_generation == generation
        && if rebuild {
            state.recreate_pending && state.recreate_generation == generation
        } else {
            state.window_created
        }
}

/// 配置重建路径绑定失败时改走一次重建（R24 P0）：快速重开可能把上一代正在
/// 注销的窗口当成可配置复用的窗口；这里把它当待销毁残留，等待/销毁后重新建窗。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_restart_as_rebuild(generation: u64, plan_nonce: u64) -> bool {
    {
        let mut state = host_state();
        if state.plan_nonce != plan_nonce
            || state.current != generation
            || !state.activity_alive
            || state.recreate_pending
        {
            return false;
        }
        state.recreate_pending = true;
        state.recreate_generation = generation;
        state.binding_check_started = false;
        // 这里只可能因「窗口缺失 / 管理表只剩 detached 条目」触发：没有可
        // 等待的真实旧标签，不能记账，否则会等一个永不注销的条目并关闭本代
        //（R32/R33 P1）。
        state.window_created = false;
        state.window_generation = 0;
        state.window_pipe_ok = false;
        state.window_condemned = true;
        state.plan_nonce = state.plan_nonce.wrapping_add(1);
        if state.barrier_wait_generation == 0 {
            state.barrier_wait_generation = if state.window_condemned_generation != 0 {
                state.window_condemned_generation
            } else if state.window_bound_generation != 0 {
                state.window_bound_generation
            } else {
                state.window_owner_generation
            };
            if state.barrier_wait_generation == state.current {
                state.barrier_wait_generation = 0;
            }
        }
    }
    host_start_binding_check(generation, true)
}

/// 计划失效或执行器提前退出：归还「已启动」位，让后续事实能重新触发。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_abandon_binding_check(generation: u64, plan_nonce: u64) {
    let mut state = host_state();
    if state.current == generation && state.plan_nonce == plan_nonce {
        state.binding_check_started = false;
    }
}

/// APK 实际 debuggable 标志（Android 宿主登记；0=未知/关闭，1=debug，2=release）。
/// 它是 APK 构建事实的独立兜底：Rust `debug_assertions` 与 Gradle 变体由 CI 配对，
/// 但门禁仍要求 APK 本体已确认非 debuggable（§5.2）。
static APK_DEBUGGABLE: std::sync::atomic::AtomicI8 = std::sync::atomic::AtomicI8::new(0);

/// 登记 APK 实际 debuggable 状态（MainActivity.onCreate 调用）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn register_apk_debuggable(debuggable: bool) {
    APK_DEBUGGABLE.store(if debuggable { 1 } else { 2 }, Ordering::SeqCst);
}

fn apk_release_verified() -> bool {
    !cfg!(target_os = "android") || APK_DEBUGGABLE.load(Ordering::SeqCst) == 2
}

/// 入口就绪事件出口（Android 由页面加载完成/GUI 采用触发，供前端刷新登录可用性）。
static ENTRY_READY_NOTIFY: std::sync::OnceLock<std::sync::Arc<dyn Fn() + Send + Sync>> =
    std::sync::OnceLock::new();

/// Android 同进程重开/配置重建（§8.21）：普通 finish() 销毁旧 Rust 主窗后，新
/// Activity 在 `super.onCreate` 返回时调用 `host_activity_ready`，由这里重建 main
/// 并核对本代 JNI 绑定；配置重建（`rebuild=false`）只复核绑定。
/// 参数 `rebuild` = 是否需要先建窗。
#[allow(clippy::type_complexity)]
static RECREATE_MAIN: std::sync::OnceLock<std::sync::Arc<dyn Fn(u64, bool, u64) + Send + Sync>> =
    std::sync::OnceLock::new();

#[cfg(not(target_os = "android"))]
fn notify_entry_ready() {
    if let Some(notify) = ENTRY_READY_NOTIFY.get() {
        notify();
    }
}

/// Android：C2 状态通知一律交给后台线程（合并突发请求）。Java Looper 上同步
/// `emit` 会取 Tauri WebView 管理表锁，而 Tao 线程可能正持该锁内联投递 JS 到
/// 有界 MainPipe；两边互等（R31 P1）。后台执行把 C2 从这条等待环里摘出。
#[cfg(target_os = "android")]
fn notify_entry_ready() {
    // 常驻 worker + 队列合并：同一时刻只有一个线程可能阻塞在管理表锁上，
    // 突发状态变化不会堆积线程（R32 P2）。
    static TX: std::sync::OnceLock<std::sync::mpsc::SyncSender<()>> = std::sync::OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
        std::thread::spawn(move || {
            while rx.recv().is_ok() {
                while rx.try_recv().is_ok() {}
                tracing::info!("C2 准入快照: {}", entry_gate_bits());
                if let Some(notify) = ENTRY_READY_NOTIFY.get() {
                    notify();
                }
            }
        });
        tx
    });
    // 容量 1：worker 阻塞期间多次变化只需一次「重新读取状态」；槽满即跳过。
    let _ = tx.try_send(());
}

/// 入口/文档凭证状态变化（受信文档注入/撤销等）时刷新前端可用性。
pub fn notify_entry_state_changed() {
    notify_entry_ready();
}

/// 归属提交的共享临界区内容（调用方已持锁且完成全部前置核对）。
fn commit_window_locked(state: &mut HostState, generation: u64, label: &str) {
    state.window_created = true;
    state.window_generation = generation;
    state.window_owner_generation = generation;
    state.window_bound_generation = generation;
    state.window_condemned = false;
    state.window_condemned_generation = 0;
    state.uncommitted_build = false;
    state.destroy_unconfirmed_generation = 0;
    state.barrier_wait_generation = 0;
    // 建窗成功不等于绑定成立：等 MainPipe 往返证实新 Activity 与 WebView 两个
    // 非空对象（以及实例同一性）后才置 ready。
    state.window_pipe_ok = false;
    // 同一次候选已收到的首航进度在提交时继承（Started 可能早于提交到达）。
    let inherit_progress = state.pending_label == label && state.entry_page_progress;
    state.main_label = label.to_string();
    state.pending_label.clear();
    state.pending_generation = 0;
    state.pending_nonce = 0;
    state.entry_reload_done = false;
    state.entry_page_progress = inherit_progress;
    WINDOW_EVER.store(true, Ordering::SeqCst);
    WINDOW_PRESENT_APP.store(true, Ordering::SeqCst);
    COLD_BUILD_HANDOFF.store(false, Ordering::SeqCst);
}

/// 建出的窗口归属裁决：目标代提交 / 活跃配置代接管 / 配置空档保留 /
/// 拒绝销毁，全部在**同一 `HOST` 更新**内决定（R36/R37 P1）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
enum SettleOutcome {
    Committed,
    Adopted,
    Retained,
    Rejected,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_settle_built_window(
    target_generation: u64,
    expect_rebuild: bool,
    plan_nonce: Option<u64>,
    label: &str,
) -> SettleOutcome {
    let mut state = host_state();
    #[cfg(target_os = "android")]
    {
        let target_ok = target_generation != 0
            && state.current == target_generation
            && state.activity_alive
            && (!expect_rebuild
                || ((state.recreate_pending && state.recreate_generation == target_generation)
                    && plan_nonce.is_none_or(|nonce| state.plan_nonce == nonce)));
        if target_ok {
            commit_window_locked(&mut state, target_generation, label);
            drop(state);
            MAIN_CREATED.store(true, Ordering::SeqCst);
            host_start_binding_check(target_generation, false);
            return SettleOutcome::Committed;
        }
        // 活跃的配置续接代：原子换成本代唯一的绑定计划（清旧 pending/失败/
        // 未确认，作废旧 nonce），再提交窗口（R37 P1）。
        if state.activity_alive
            && state.config_rebuild
            && !state.window_created
            && state.current != target_generation
        {
            let current = state.current;
            state.recreate_pending = false;
            state.recreate_generation = 0;
            state.recreate_failed = false;
            state.binding_check_started = false;
            state.plan_nonce = state.plan_nonce.wrapping_add(1);
            state.destroy_unconfirmed_generation = 0;
            state.retained_label.clear();
            commit_window_locked(&mut state, current, label);
            drop(state);
            MAIN_CREATED.store(true, Ordering::SeqCst);
            host_start_binding_check(current, false);
            return SettleOutcome::Adopted;
        }
        // 配置空档（旧实例已退、下一代尚未 begin）：保留给下一代接管。
        if !state.activity_alive && state.expect_config_continuation {
            state.window_condemned = false;
            state.uncommitted_build = false;
            state.retained_label = label.to_string();
            state.destroy_unconfirmed_generation = 0;
            state.recreate_failed = false;
            state.pending_label.clear();
            state.pending_generation = 0;
            state.pending_nonce = 0;
            WINDOW_PRESENT_APP.store(true, Ordering::SeqCst);
            return SettleOutcome::Retained;
        }
        // 拒绝也在同一更新内完成候选清除、判废与按本次标签记账（R38 P1）。
        if state.pending_label == label {
            state.pending_label.clear();
            state.pending_generation = 0;
            state.pending_nonce = 0;
        }
        note_destroy_label_locked(&mut state, label);
        state.window_condemned = true;
        state.uncommitted_build = false;
        if state.window_generation == 0 || state.window_generation == target_generation {
            state.destroy_unconfirmed_generation =
                state.destroy_unconfirmed_generation.max(target_generation);
        }
        SettleOutcome::Rejected
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (expect_rebuild, plan_nonce);
        commit_window_locked(&mut state, target_generation, label);
        drop(state);
        MAIN_CREATED.store(true, Ordering::SeqCst);
        SettleOutcome::Committed
    }
}

/// 截止与计划在同一 HOST 快照内判定（屏障/建窗回执接受；R39 P2）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_plan_valid_before(
    generation: u64,
    rebuild: bool,
    plan_nonce: u64,
    deadline: std::time::Instant,
) -> bool {
    let state = host_state();
    if std::time::Instant::now() > deadline {
        return false;
    }
    state.plan_nonce == plan_nonce
        && state.current == generation
        && state.activity_alive
        && state.activity_registered_generation == generation
        && if rebuild {
            state.recreate_pending && state.recreate_generation == generation
        } else {
            state.window_created
        }
}

/// 宽限取柄接受：截止、计划与窗口归属同一快照（R39 P2）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_grace_accept(generation: u64, plan_nonce: u64, deadline: std::time::Instant) -> bool {
    let state = host_state();
    std::time::Instant::now() <= deadline
        && state.current == generation
        && state.plan_nonce == plan_nonce
        && state.activity_alive
        && state.window_created
        && state.window_generation == generation
}

/// 建窗回执超时的同锁裁决（R31 P1）：
/// - `Some(true)`：同一计划已提交窗口，继续绑定核对；
/// - `Some(false)`：未提交，已在同一临界区撤销计划并登记失败/未确认；
/// - `None`：计划已变，调用方不得写任何状态。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_recreate_timeout(generation: u64, plan_nonce: u64) -> Option<bool> {
    let mut state = host_state();
    if state.current != generation || state.plan_nonce != plan_nonce {
        return None;
    }
    if state.window_created && state.window_generation == generation {
        return Some(true);
    }
    state.recreate_pending = false;
    state.recreate_generation = 0;
    state.recreate_failed = true;
    state.window_created = false;
    state.window_generation = 0;
    state.window_pipe_ok = false;
    state.binding_check_started = false;
    // 超时即撤销本次候选：在途 Tao 建窗的页面事件不得再改入口文档状态
    //（R35 P1）。
    if state.pending_nonce == plan_nonce {
        state.pending_label.clear();
        state.pending_generation = 0;
        state.pending_nonce = 0;
    }
    // 本次计划在途的构建不会再提交（pending 已清）；未提交位一并归还，
    // 否则新代配置复用会被永远挡在 adopt 之外（R33 P1）。
    state.uncommitted_build = false;
    if state.destroy_unconfirmed_generation == 0
        || generation > state.destroy_unconfirmed_generation
    {
        state.destroy_unconfirmed_generation = generation;
    }
    drop(state);
    notify_entry_ready();
    Some(false)
}

/// 判废与注销记账在同一 `HOST` 更新内完成（R35 P1）：返回 Some(标签) =
/// 本代仍持有该窗、已标记待销毁并记账；None = 新代已接管，不得销毁/记账。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_condemn_owned_window(generation: u64, plan_nonce: u64) -> Option<String> {
    let mut state = host_state();
    if state.plan_nonce == plan_nonce
        && state.current == generation
        && state.window_created
        && state.window_generation == generation
    {
        let label = state.main_label.clone();
        state.window_condemned = true;
        note_destroy_label_locked(&mut state, &label);
        Some(label)
    } else {
        None
    }
}

/// 当前窗口是否仍归该代所有（销毁失败候选前必须核对；R19 P1-01）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_window_owned_by(generation: u64) -> bool {
    let state = host_state();
    state.current == generation && state.window_created && state.window_generation == generation
}

/// 本代 JNI 绑定已由一次 MainPipe 往返证实（R17 P0-01）。返回 false = 代次已变，
/// 调用方不得清 pending/不得放开入口。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_window_pipe_verified(generation: u64, plan_nonce: u64) -> bool {
    let mut state = host_state();
    if state.plan_nonce != plan_nonce
        || state.current != generation
        || !state.activity_alive
        || !state.window_created
        || state.window_generation != generation
    {
        return false;
    }
    state.window_pipe_ok = true;
    state.window_bound_generation = generation;
    drop(state);
    tracing::info!(
        "C2 绑定已确认: gen={generation} nonce={plan_nonce} {}",
        entry_gate_bits()
    );
    if host_ready() {
        notify_entry_ready();
    }
    true
}

/// 重建完工：在同一把锁内提交窗口事实、删 pending（R17 P0-01）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_recreate_completed(generation: u64, plan_nonce: u64) -> bool {
    let mut state = host_state();
    if state.current != generation || state.plan_nonce != plan_nonce || !state.activity_alive {
        return false;
    }
    if state.window_generation != generation || !state.window_pipe_ok {
        return false;
    }
    state.recreate_pending = false;
    state.recreate_generation = 0;
    drop(state);
    if host_ready() {
        notify_entry_ready();
    }
    true
}

/// 重建失败：本代入口关闭，直到下一次 Activity 登记（R17 P0-01）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_recreate_failed(generation: u64, plan_nonce: u64) {
    let mut state = host_state();
    if state.current == generation && state.plan_nonce == plan_nonce {
        state.recreate_pending = false;
        state.recreate_generation = 0;
        state.recreate_failed = true;
        state.window_created = false;
        state.window_generation = 0;
        state.window_pipe_ok = false;
        state.binding_check_started = false;
    }
    drop(state);
    notify_entry_ready();
}

/// GUI 已采用共享运行时（`start_agent_inner` 完成后调用）。这是三项握手之一；
/// 若它最后到，就绪事件在此发出。采用事实是进程级的（Activity 重建不重跑装配），
/// 但绑定到调用时的代次（R17 P1-01）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn host_gui_adopted() {
    GUI_ADOPTED.store(true, Ordering::SeqCst);
    {
        let mut state = host_state();
        state.gui_adopted = true;
        state.gui_adopted_generation = state.current;
    }
    if host_ready() {
        notify_entry_ready();
    }
}

/// GUI 装配失败：入口永久关闭（不再把活动 Activity 一直当作「握手等待」）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn mark_gui_assembly_failed() {
    GUI_ASSEMBLY_FAILED.store(true, Ordering::SeqCst);
}

/// 入口文档代次（每次 Activity 登记/导航开始自增；文档握手与 Windows 准入代次）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn host_doc_epoch() -> u64 {
    host_state().doc_epoch
}

/// 建窗尝试计数：每次尝试分配唯一标签（首次仍是 `main`）。
static NEXT_MAIN_ATTEMPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 当前入口主窗标签（尚未提交过 = `main`）。
pub fn main_label() -> String {
    let state = host_state();
    if state.main_label.is_empty() {
        MAIN_LABEL.to_string()
    } else {
        state.main_label.clone()
    }
}

fn clear_pending_main_label(label: &str) {
    let mut state = host_state();
    if state.pending_label == label {
        state.pending_label.clear();
        state.pending_generation = 0;
        state.pending_nonce = 0;
    }
}

/// 标签是否属于**当前有效**的入口实例：已提交且归本代的窗口，或仍绑定在
/// 有效计划上的候选（R34 P1：仅字符串相等不够，失效计划的标签不算）。
pub(crate) fn label_valid_locked(state: &HostState, label: &str) -> bool {
    // 桌面是单窗口、无 Activity 代次：只按标签判定。
    if !cfg!(target_os = "android") {
        return label == state.main_label
            || (!state.pending_label.is_empty() && label == state.pending_label);
    }
    let main_ok = state.activity_alive
        && state.window_created
        && state.window_generation == state.current
        && !state.window_condemned
        && label == state.main_label;
    let pending_ok = state.activity_alive
        && !state.recreate_failed
        && !state.pending_label.is_empty()
        && label == state.pending_label
        && state.current == state.pending_generation
        && (state.pending_nonce == 0 || state.plan_nonce == state.pending_nonce);
    main_ok || pending_ok
}

pub fn is_main_or_pending_label(label: &str) -> bool {
    label_valid_locked(&host_state(), label)
}

/// 当前已提交、归本代且存活的入口窗口标签（无 = 对外不可用）。
pub fn entry_window_label() -> Option<String> {
    entry_window_label_locked(&host_state())
}

fn note_destroy_label_locked(state: &mut HostState, label: &str) {
    if !label.is_empty() && !state.destroy_labels.iter().any(|item| item == label) {
        state.destroy_labels.push(label.to_string());
    }
}

/// 待等待注销的旧入口标签快照（执行器建新窗前逐个等待管理表消失）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_pending_destroy_labels() -> Vec<String> {
    host_state().destroy_labels.clone()
}

/// 只在截止内结账（删账与时间检查同一 HOST 临界区；R38 P2）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_forget_destroy_label_before(label: &str, deadline: std::time::Instant) -> bool {
    let mut state = host_state();
    if std::time::Instant::now() > deadline {
        return false;
    }
    let before = state.destroy_labels.len();
    state.destroy_labels.retain(|item| item != label);
    state.destroy_labels.len() != before
}

/// 本代入口页面与受信文档都已完成且属于当前主标签（绑定后补载判据）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_page_or_doc_current(generation: u64) -> bool {
    let (page_ready, label, epoch) = {
        let state = host_state();
        if state.current != generation || !state.activity_alive {
            return false;
        }
        (state.page_ready, state.main_label.clone(), state.doc_epoch)
    };
    page_ready && crate::web_commands::trusted_document_is_current(&label, epoch)
}

/// 提交完成后的窗口身份（不再要求 recreate_pending：完成提交会清掉它）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_window_identity_valid(generation: u64, plan_nonce: u64) -> bool {
    let state = host_state();
    state.current == generation
        && state.plan_nonce == plan_nonce
        && state.activity_alive
        && state.window_created
        && state.window_generation == generation
        && !state.window_condemned
        && !state.recreate_failed
}

/// 当前 Activity 代次（0 = 无 GUI 预期；服务无头重启时用于区分真正的无头）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn host_generation() -> u64 {
    host_state().current
}

/// 标签匹配的导航开始：标签校验与页面/文档撤销在同一次 `HOST` 更新里完成
///（R33 P1：旧标签不能先过检查、再撤销新窗口身份）。返回是否接受。
pub fn host_navigation_started_for_label(label: &str) -> bool {
    let mut state = host_state();
    if !label_valid_locked(&state, label) {
        return false;
    }
    let revoked_epoch = state.doc_epoch;
    state.page_ready = false;
    state.doc_confirmed = false;
    state.entry_page_progress = true;
    // 文档代次推进：本代旧文档的挑战与 Windows 准入代次一起作废。
    // Android 的 Started（含原生同 URL reload）也走这条同步撤销路径
    //（R30 P1）；同一加载的 Finished 在送达时捕获新 epoch。
    state.doc_epoch = state.doc_epoch.wrapping_add(1);
    // 只清除被这次撤销覆盖的记录（同标签 + 撤销前 epoch；固定锁序
    // HOST → TRUSTED_DOC；R36 P1）。
    crate::web_commands::clear_trusted_document_if(label, revoked_epoch);
    drop(state);
    // 撤销也是状态变化：前端需要刷新「入口不可用」。
    notify_entry_ready();
    true
}

/// 导航开始（Windows 主窗导航处理器调用）：撤销当前入口文档/页面事实。
#[cfg(not(target_os = "android"))]
pub fn host_navigation_started() {
    let _ = host_navigation_started_for_label(&main_label());
}

/// Finished 事件已送达（异步核验前先记进度，避免被补载误判为无进展）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn host_page_finished_seen(label: &str) {
    let mut state = host_state();
    if label_valid_locked(&state, label) {
        state.entry_page_progress = true;
    }
}

/// 本代入口文档加载完成：generation、epoch、标签资格与写入在同一临界区
///（R35 P1）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn host_page_ready_for_label(generation: u64, label: &str, expected_epoch: u64) {
    let mut state = host_state();
    if state.current != generation
        || !state.activity_alive
        || state.doc_epoch != expected_epoch
        || !label_valid_locked(&state, label)
    {
        return;
    }
    state.page_ready = true;
    state.entry_page_progress = true;
    drop(state);
    if host_ready() {
        notify_entry_ready();
    }
}

/// 宿主准入三态（§8.16）：`Waiting` 只用于「GUI 正在握手」，重投候选必须保留；
/// `Closed` 是永久关闭（无 GUI 预期/平台或构建关闭/配置异常）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostAdmission {
    Closed,
    Waiting,
    Ready(u64),
}

/// 当前宿主准入事实（唯一出口：重投、提交入口、运行期复核都从这里读）。
pub fn entry_admission() -> HostAdmission {
    if cfg!(debug_assertions) || tauri::is_dev() || !platform_enabled() {
        return HostAdmission::Closed;
    }
    if CONFIG_ANOMALY.load(Ordering::SeqCst)
        || GUI_ASSEMBLY_FAILED.load(Ordering::SeqCst)
        || (cfg!(target_os = "android") && APK_DEBUGGABLE.load(Ordering::SeqCst) == 1)
    {
        return HostAdmission::Closed;
    }
    // CSP 尚未登记（APK 服务线早于 GUI setup）= 初始化中；已登记但不合格才关闭。
    if CSP_INITIALIZED.load(Ordering::SeqCst) && !CSP_OK.load(Ordering::SeqCst) {
        return HostAdmission::Closed;
    }
    // 三态与代次来自**同一把锁下的同一快照**（R16 P1-02）：不能把旧代的 ready
    // 与刚登记的新代拼在一起。重建 pending/失败与窗口归属同锁（R17 P0-01）。
    let state = host_state();
    // 旧代失败位是**按代**的事实：系统已明确在做配置续接时，新代尚未登记，
    // 不能让它把续接空档关成 Closed（R33 P1）。全局关闭条件已在上面返回。
    if state.recreate_failed && !state.expect_config_continuation {
        return HostAdmission::Closed;
    }
    let ready = if cfg!(windows) {
        state.window_created && state.doc_confirmed
    } else if cfg!(target_os = "android") {
        apk_release_verified()
            && !state.recreate_pending
            && state.activity_alive
            && state.window_created
            && state.window_generation == state.current
            && state.window_pipe_ok
            && state.page_ready
            && state.gui_adopted
            && state.gui_adopted_generation == state.current
            && state.doc_confirmed
    } else {
        false
    };
    if ready {
        return HostAdmission::Ready(admission_generation(&state));
    }
    // 初始化中：Windows 等脚本握手；Android 等 Activity 代次/页面/GUI 采用/重建。
    // 无 Activity 登记的 APK 服务线（开机广播/粘性重启）没有 GUI 会在本进程里
    // 握手，按 Closed 收口而不是一直 Waiting（R17 P1-02）。
    // 配置重建的续接空档（旧实例已退、新实例尚未 begin）仍算有 GUI 预期，
    // 保留重投候选；真正无头（无存活 Activity 且无续接预期）立即 Closed（R32 P1）。
    let gui_expected =
        (state.current > 0 && state.activity_alive) || state.expect_config_continuation;
    if cfg!(windows) || gui_expected {
        HostAdmission::Waiting
    } else {
        HostAdmission::Closed
    }
}

/// 准入代次：Android = 当前 Activity 代次；Windows = 入口文档代次（文档每次
/// 导航/重建都推进，重投因此随文档撤销失效，R18 P1-02）。
fn admission_generation(state: &HostState) -> u64 {
    if cfg!(windows) {
        state.doc_epoch
    } else {
        state.current
    }
}

/// 诊断：准入相关字段的单行快照（真机日志定位用；不含任何凭据）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn entry_gate_bits() -> String {
    let state = host_state();
    let HostState {
        current,
        activity_alive,
        activity_registered_generation,
        recreate_pending,
        recreate_generation,
        recreate_failed,
        window_created,
        window_generation,
        window_pipe_ok,
        page_ready,
        entry_page_progress,
        doc_confirmed,
        gui_adopted,
        gui_adopted_generation,
        doc_epoch,
        plan_nonce,
        entry_reload_done,
        ..
    } = *state;
    drop(state);
    format!(
        "adm={:?} cur={} alive={} reg={} pend={}/{} fail={} win={}/{} pipe={} page={} prog={} doc={} gui={}/{} epoch={} nonce={} reload={} apk={} csp={}",
        entry_admission(),
        current,
        activity_alive,
        activity_registered_generation,
        recreate_pending,
        recreate_generation,
        recreate_failed,
        window_created,
        window_generation,
        window_pipe_ok,
        page_ready,
        entry_page_progress,
        doc_confirmed,
        gui_adopted,
        gui_adopted_generation,
        doc_epoch,
        plan_nonce,
        entry_reload_done,
        APK_DEBUGGABLE.load(Ordering::SeqCst),
        CSP_OK.load(Ordering::SeqCst),
    )
}

/// 宿主就绪：Windows 建窗成功即可；Android 必须同时满足 APK 实际非 debuggable、
/// 当前代存活、Rust 主窗已建且 JNI 绑定已证实、本代 WebView 完成入口加载、
/// GUI 已采用共享 runtime。
pub fn host_ready() -> bool {
    if cfg!(windows) {
        let state = host_state();
        state.window_created && state.doc_confirmed
    } else if cfg!(target_os = "android") {
        let state = host_state();
        apk_release_verified()
            && !state.recreate_pending
            && !state.recreate_failed
            && state.activity_alive
            && state.window_created
            && state.window_generation == state.current
            && state.window_pipe_ok
            && state.page_ready
            && state.gui_adopted
            && state.gui_adopted_generation == state.current
            && state.doc_confirmed
    } else {
        false
    }
}

/// 打包入口文档的就绪握手（R15 P1-01）：由**内嵌前端脚本**加载后调用。调用本身
/// 证明当前主 WebView 成功执行了打包资产里的 JS（失败页/旧实例残留不会调用），
/// 与 URL/实例/代次事实一起构成「当前代文档可用」的见证。不经过 `require_entry`
/// 自身门禁（该命令就是握手），但其余发布/配置/窗口事实全部照查。
/// 永久关闭原因（debug/dev / 平台未开 / 配置异常 / GUI 装配失败 / APK 明确
/// debuggable）。`None` = 仍可能就绪（含初始化中）。握手入口在核验文档凭证
/// **之前**用它返回终态，避免缺 token 时永远走不到终止分支（R21 P1-02）。
fn entry_closed_reason() -> Option<&'static str> {
    if cfg!(debug_assertions) || tauri::is_dev() {
        return Some("仅发布构建可用");
    }
    if !platform_enabled() {
        return Some("当前平台未开放");
    }
    if CONFIG_ANOMALY.load(Ordering::SeqCst) {
        return Some("宿主配置异常");
    }
    if GUI_ASSEMBLY_FAILED.load(Ordering::SeqCst) {
        return Some("宿主装配失败，入口永久关闭");
    }
    if cfg!(target_os = "android") && APK_DEBUGGABLE.load(Ordering::SeqCst) == 1 {
        return Some("APK 为调试构建");
    }
    None
}

/// 供握手命令在核验凭证前判断永久关闭。
pub fn entry_closed() -> Option<String> {
    entry_closed_reason().map(|reason| format!("unsupported：{reason}"))
}

pub fn confirm_entry_document<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    expected_epoch: u64,
) -> Result<(), String> {
    // 永久关闭与暂态必须分开（R20/R21 P1-02）：GUI 装配失败/debuggable 都已在
    // `entry_admission` 里是 Closed，握手也必须是终止态，不能一直 pending。
    if let Some(reason) = entry_closed_reason() {
        return Err(format!("unsupported：{reason}"));
    }
    // 「初始化中」与「永久关闭」分开编码（R19 P1-02）：CSP 尚未登记、主窗
    // 尚未提交都是启动期暂态，前端应继续有限重试；已登记但不合格才终止。
    if !CSP_INITIALIZED.load(Ordering::SeqCst) || !MAIN_CREATED.load(Ordering::SeqCst) {
        return Err("pending：入口初始化中".into());
    }
    if !CSP_OK.load(Ordering::SeqCst) {
        return Err("unsupported：当前运行环境无法强制禁止子帧".into());
    }
    let Some(main) = entry_window_label() else {
        return Err("pending：入口窗口尚未提交".into());
    };
    let expected_label = webview.label().to_string();
    if expected_label != main || webview.window().label() != main {
        return Err("unsupported：该操作仅允许主窗口调用".into());
    }
    // URL 查询失败是暂态（不是「永久关闭」）：报 pending 让前端有限重试，
    // 不能因此停止监听状态事件（R21 P1-02）。
    let url = webview
        .url()
        .map_err(|_| "pending：无法确认调用文档来源".to_string())?;
    if !is_entry_url(&url) {
        return Err("unsupported：调用方不是打包入口文档".into());
    }
    // 文档握手只对本代「已加载完成的入口文档」生效：`page_ready` 由本代同一
    // WebView 的 Finished 置位、任何导航开始即撤销（R17 P1-01）。仅凭处理时的
    // URL 不能排除旧文档晚到的 IPC。
    let doc_admissible = |state: &HostState| {
        // 文档代次必须与调用方核验挑战时读到的一致：挑战、代次与页状态在同一次
        // 提交里复核，跨导航/换代的晚到握手不能写回布尔（R18 P1-01）。
        // 标签也必须在同一把锁内仍属于当前提交窗口（R34 P1）。
        if state.doc_epoch != expected_epoch
            || state.main_label != expected_label
            || state.window_generation != state.current
        {
            return false;
        }
        if cfg!(target_os = "android") {
            state.activity_alive
                && !state.recreate_pending
                && !state.recreate_failed
                && state.window_created
                && state.window_generation == state.current
                && state.window_pipe_ok
                && state.page_ready
        } else {
            state.window_created
        }
    };
    {
        let state = host_state();
        if !doc_admissible(&state) {
            return Err("pending：入口文档尚未完成本代加载".into());
        }
    }
    let mut state = host_state();
    // 复核后再提交：上面的检查与这里之间可能开始了新导航（撤销 page_ready）。
    if !doc_admissible(&state) {
        return Err("pending：入口文档尚未完成本代加载".into());
    }
    let was_confirmed = state.doc_confirmed;
    state.doc_confirmed = true;
    drop(state);
    // 只有首次把文档事实推进为「已确认」才广播（R19 P0-02）：重复握手是幂等
    // 的，若每次成功都发 `c2-entry-ready`，前端监听后会再握手，形成无限 IPC 循环。
    if !was_confirmed && host_ready() {
        notify_entry_ready();
    }
    Ok(())
}

/// Android：登记当前 Activity 创建的主 WebView（JNI 全局引用，用于页面回调的
/// 实例身份比较；旧实例晚到的回调不会把新代标成就绪）。
#[cfg(target_os = "android")]
pub fn android_webview_created(
    generation: u64,
    env: &mut jni::JNIEnv<'_>,
    webview: &jni::objects::JObject<'_>,
) {
    // 旧代晚到的创建回调不得覆盖新代登记（只接受当前代）。
    if generation != host_generation() {
        return;
    }
    match env.new_global_ref(webview) {
        Ok(reference) => {
            if let Ok(mut slot) = ANDROID_WEBVIEW.lock() {
                *slot = Some((generation, reference));
            }
        }
        Err(error) => tracing::warn!("C2：登记 Activity WebView 身份失败: {error}"),
    }
}

/// Android：导航开始（仅当前代、且回调来自已登记的同一 WebView）。
#[cfg(target_os = "android")]
pub fn android_page_started<R: tauri::Runtime>(webview: &tauri::Webview<R>) {
    // R30/R33 P1：Started 在送达时**同步**建立新的加载身份（推进 epoch）并撤下
    // 页面就绪与旧受信文档；标签校验与撤销同锁完成，旧标签事件不生效。
    let _ = host_navigation_started_for_label(webview.label());
}

/// Android：入口文档加载完成（URL 已由调用方核对；这里再核对 WebView 实例）。
#[cfg(target_os = "android")]
pub fn android_page_finished<R: tauri::Runtime>(webview: &tauri::Webview<R>) {
    if !is_main_or_pending_label(webview.label()) {
        return;
    }
    host_page_finished_seen(webview.label());
    let epoch = host_doc_epoch();
    let label = webview.label().to_string();
    android_with_matching_webview(webview, move |generation| {
        // generation/epoch/标签资格与写入在同一临界区（R35 P1）。
        host_page_ready_for_label(generation, &label, epoch);
    });
}

#[cfg(target_os = "android")]
fn android_with_matching_webview<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    action: impl FnOnce(u64) + Send + 'static,
) {
    let result = webview.with_webview(move |platform| {
        platform.jni_handle().exec(|env, _activity, candidate| {
            let current = host_generation();
            let matches = ANDROID_WEBVIEW
                .lock()
                .ok()
                .and_then(|slot| {
                    slot.as_ref().map(|(generation, reference)| {
                        *generation == current
                            && env
                                .is_same_object(candidate, reference.as_obj())
                                .unwrap_or(false)
                    })
                })
                .unwrap_or(false);
            if matches {
                action(current);
            }
        });
    });
    if let Err(error) = result {
        tracing::warn!("C2：无法核对主 WebView 身份: {error}");
    }
}

/// 启动期 CSP 判定（与 `require_entry` 共用同一份事实）。`CSP_INITIALIZED` 区分
/// 「尚未登记」（GUI setup 前的服务线，属初始化中）与「已登记但不合格」（永久关闭）。
static CSP_OK: AtomicBool = AtomicBool::new(false);
static CSP_INITIALIZED: AtomicBool = AtomicBool::new(false);
/// GUI 装配失败（start_agent 出错）：入口永久关闭，不再把活动 Activity 当 Waiting。
static GUI_ASSEMBLY_FAILED: AtomicBool = AtomicBool::new(false);

/// 当前发布平台是否在阶段位里开放。
pub fn platform_enabled() -> bool {
    match C2_STAGE {
        1 => cfg!(windows),
        2 => cfg!(windows) || cfg!(target_os = "android"),
        _ => false,
    }
}

/// 入口文档的唯一来源：本机打包资产（custom protocol）。
///
/// Windows/Android 的 wry 用 `http(s)://tauri.localhost`；只接受这两个 scheme、
/// 精确 host、无端口、根路径或 `index.html`、无查询串。hash 路由不影响导航。
fn is_entry_url(url: &tauri::Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.host_str() == Some("tauri.localhost")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.path(), "/" | "/index.html")
        && url.query().is_none()
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn is_entry_url_str(url: &str) -> bool {
    tauri::Url::parse(url)
        .map(|url| is_entry_url(&url))
        .unwrap_or(false)
}

/// CSP 必需指令：frame-src/object-src 精确 `'none'`，child-src 缺省或 `'none'`。
///
/// 判定实现在 `c2_guard`（与 build.rs 共用）：按 map 语义拒绝重复指令，dev 口径
/// 优先 `dev_csp`（与 tauri-codegen 的回落一致）。
fn csp_allows_entry(config: &tauri::Config) -> bool {
    c2_guard::assert_entry_csp(c2_guard::entry_csp(config, tauri::is_dev())).is_ok()
}

/// 启动时登记 CSP 判定；`web_vendors.entry_supported` 与入口守卫共用。
pub fn init_entry_gate(config: &tauri::Config) {
    let ok = csp_allows_entry(config);
    CSP_OK.store(ok, Ordering::SeqCst);
    CSP_INITIALIZED.store(true, Ordering::SeqCst);
    if !ok {
        tracing::warn!("CSP 未禁止子帧/对象：免费网页模型入口按 unsupported 处理");
    }
    // 初始化完成是状态变化（pending → 可用/不可用）：唤醒前端在途/退避中的
    // 握手补跑一次（R20 P1-02）。
    notify_entry_state_changed();
}

/// 不需要调用方窗口的全局入口事实（前端展示用；真正的放行还要过 `require_entry`）。
///
/// 与 `require_entry` 共用**同一个准入出口**（`entry_admission`）：展示面不能把
/// Closed（配置异常/GUI 装配失败/debuggable/平台关闭）或 Waiting 报成可用。
pub fn global_entry_supported() -> bool {
    matches!(entry_admission(), HostAdmission::Ready(_))
}

/// 构建期/启动期共用的 Context 校验（发布构建的信任不变式 I1/I2/I4）。
///
/// 返回 `Err` 即异常：调用方必须在 `Builder::build`/`run` 之前同步退出，
/// 绝不能让一份可疑配置进入可服务状态。
pub fn validate_context<R: tauri::Runtime>(context: &tauri::Context<R>) -> Result<(), String> {
    let config = context.config();
    let dev = tauri::is_dev();
    // 发布构建必须是 custom-protocol 口径（否则 tauri 走 dev 分支，入口永远无法按
    // 打包资产加载）。设计 v20 §5.1：release 构建统一加 tauri/custom-protocol。
    if !cfg!(debug_assertions) && dev {
        return Err("C2：发布构建缺少 custom-protocol（tauri::is_dev 仍为真）".into());
    }
    if !config.app.windows.is_empty() {
        return Err("C2：tauri 配置不允许预建窗口（唯一主窗口必须由 setup 创建）".into());
    }
    if config.app.security.asset_protocol.enable {
        return Err("C2：不允许启用 assetProtocol".into());
    }
    match config.build.dev_url.as_ref() {
        Some(_) if !dev => return Err("C2：发布配置不允许 devUrl".into()),
        // dev+devUrl：与 tauri-codegen 同口径（不内嵌资产），只校验协议/主机。
        Some(url) => c2_guard::check_dev_url(url)?,
        None => {}
    }
    match config.build.frontend_dist.as_ref() {
        Some(tauri::utils::config::FrontendDist::Directory(dir)) if !dir.as_os_str().is_empty() => {
        }
        _ => return Err("C2：frontendDist 必须是目录（内嵌打包资产）".into()),
    }
    // dev+devUrl 时 assets() 为空（tauri-codegen 同口径）；其余情形必须能读到入口。
    if !(dev && config.build.dev_url.is_some()) {
        let key = tauri::utils::assets::AssetKey::from("index.html");
        if context.assets().get(&key).is_none() {
            return Err("C2：内嵌资产缺少入口 index.html".into());
        }
    }
    c2_guard::assert_entry_csp(c2_guard::entry_csp(config, dev))?;
    // 构建期（build.rs）与 codegen 是两次独立读取：生效配置必须逐字节一致。
    if c2_guard::config_facts(config) != C2_CONFIG_FACTS {
        return Err("C2：生效配置与构建期校验的配置不一致".into());
    }
    Ok(())
}

/// 在 `setup` 里创建唯一主窗口，并安装导航/新窗口拦截。
///
/// dev 模式允许的开发服务器导航：与 devUrl 同源（scheme/host/有效端口），路径不限
/// （前端路由由 dev server 处理）。发布构建不走这里。
fn is_dev_navigation(url: &tauri::Url, dev: &tauri::Url) -> bool {
    url.scheme() == dev.scheme()
        && url.host_str() == dev.host_str()
        && url.port_or_known_default() == dev.port_or_known_default()
        && url.username().is_empty()
        && url.password().is_none()
}

/// 窗口属性沿用原配置窗口（标题、尺寸、无边框、阴影）。创建失败直接终止——
/// 没有主窗口就没有可服务的入口，继续运行只会留下不确定状态。
pub fn create_main_window<R: tauri::Runtime, M: tauri::Manager<R>>(app: &M) -> Result<(), String> {
    // Android setup 运行在 Tao 线程，可能早于 Tao context / wry 代理登记
    // （直接建窗会 NoAvailableActivity 或 wry panic）。这里只安装执行器并登记
    // 「首窗需求」，由已完成 `super.onCreate` 登记的代次在 ready 后领取（R33 P1）。
    #[cfg(target_os = "android")]
    {
        install_recreate_executor(app);
        COLD_BUILD_HANDOFF.store(true, Ordering::SeqCst);
        let _ = host_schedule_rebuild_for_current();
        Ok(())
    }
    #[cfg(not(target_os = "android"))]
    {
        create_main_window_impl(app, false, None, None, None).map(|_| ())
    }
}

/// 冷启动建窗被换代打断：为当前代安排一次重建（执行器已在建窗前安装）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn host_schedule_rebuild_for_current() -> bool {
    let mut state = host_state();
    let generation = state.current;
    if generation == 0 {
        return false;
    }
    if !state.activity_alive {
        // 无存活宿主：只留交接记录（调用方置 COLD_BUILD_HANDOFF），不写
        // pending——否则无 GUI 预期时准入会一直 Waiting（R31 P1）。新代的
        // begin 会按交接标志自行进入重建。
        return true;
    }
    if state.window_created {
        let label = state.main_label.clone();
        note_destroy_label_locked(&mut state, &label);
    }
    state.recreate_pending = true;
    state.recreate_generation = generation;
    state.window_created = false;
    state.window_generation = 0;
    state.window_pipe_ok = false;
    state.binding_check_started = false;
    state.plan_nonce = state.plan_nonce.wrapping_add(1);
    if state.barrier_wait_generation == 0 {
        let target = if state.window_condemned_generation != 0 {
            state.window_condemned_generation
        } else if state.window_bound_generation != 0 {
            state.window_bound_generation
        } else {
            state.window_owner_generation
        };
        if target != 0 && target != generation {
            state.barrier_wait_generation = target;
        }
    }
    let registered = state.activity_registered_generation == generation;
    drop(state);
    if !registered {
        // Activity 已 begin 但 Tao/wry 还没登记：保留 pending，等 ready 启动；
        // 提前启动会让屏障选中旧代理、建窗落到旧 Activity（R32 P1）。
        return true;
    }
    let started = host_start_binding_check(generation, true);
    // 已被 ready 领取也算「已交接」。
    started || {
        let state = host_state();
        state.current != generation || state.recreate_pending || state.binding_check_started
    }
}

/// 唯一建窗函数（`setup` 与 Android 同进程重开共用）。`allow_existing` 只由重开
/// 路径使用：窗口已被并发的重建建出且归属目标代时视为成功（幂等），不置配置异常。
/// `generation` 由重建任务以**不可变参数**传入（R17 P0-01）：建窗闭包不再读「执行
/// 时的当前代」，避免在排队期间换代后把窗口登记给错误的一代。
fn create_main_window_impl<R: tauri::Runtime, M: tauri::Manager<R>>(
    app: &M,
    allow_existing: bool,
    generation: Option<u64>,
    plan_nonce: Option<u64>,
    deadline: Option<std::time::Instant>,
) -> Result<Option<tauri::WebviewWindow<R>>, String> {
    let target_generation = generation.unwrap_or_else(host_generation);
    // 先装执行器与窗口存在探测器，再提交任何窗口事实：冷启动的 Activity 通知
    // 可能先到，主窗提交后到的触发路径必须能拿到执行器（R18 P0-01）。
    #[cfg(target_os = "android")]
    install_recreate_executor(app);
    if allow_existing {
        // 只有「已存在的窗口确属目标代」才认作幂等成功；标签相同不代表归属。
        let owned = {
            let state = host_state();
            state.current == target_generation
                && state.activity_alive
                && state.window_created
                && state.window_generation == target_generation
                && plan_nonce.is_none_or(|nonce| state.plan_nonce == nonce)
        };
        if owned {
            if let Some(existing) = app.get_webview_window(&main_label()) {
                MAIN_CREATED.store(true, Ordering::SeqCst);
                // 只读取并核对**一次**实例，返回同一对象（R21 P1-01）。
                return Ok(Some(existing));
            }
            // 已提交却定位不到运行时窗口：不能再建第二个，按失败关闭本代。
            return Err("C2：已提交的主窗无法定位（运行时未接受）".into());
        }
    }
    // 每次尝试用唯一标签：Tauri 在运行时建窗失败时仍会发布同名 detached
    // 句柄（`CreateWindow` 的错误只被记录），固定标签会被一次伪成功永久占用，
    // 后续重开全部卡在「旧标签仍在」（R31 P1）。
    let attempt = NEXT_MAIN_ATTEMPT.fetch_add(1, Ordering::SeqCst) + 1;
    let label = if attempt == 1 {
        MAIN_LABEL.to_string()
    } else {
        format!("{MAIN_LABEL}-{attempt}")
    };
    // dev + devUrl 时主窗口首航就是 devUrl（tauri 的 WebviewUrl::App 解析到它）：
    // 导航策略必须放行该开发源，否则首航会被白名单取消（R2 P1-07）。发布构建
    // （is_dev=false）永远只认打包入口，devUrl 配置本身也已被 validate_context 拒绝。
    let dev_url = if tauri::is_dev() {
        app.config().build.dev_url.clone()
    } else {
        None
    };
    #[cfg(target_os = "android")]
    let builder = tauri::WebviewWindowBuilder::new(
        app,
        label.as_str(),
        tauri::WebviewUrl::App("index.html".into()),
    )
    .title("RClaw")
    .inner_size(960.0, 640.0)
    .min_inner_size(360.0, 480.0);
    #[cfg(not(target_os = "android"))]
    let builder = tauri::WebviewWindowBuilder::new(
        app,
        label.as_str(),
        tauri::WebviewUrl::App("index.html".into()),
    )
    .title("RClaw")
    .inner_size(960.0, 640.0)
    .min_inner_size(880.0, 600.0)
    .decorations(false)
    .shadow(true);
    // 从 build 开始到提交/失败收尾之前，窗口都不允许被新代接管（Tauri 在
    // build 返回前已发布窗口，R26/R27 P1）。setup 路径同样适用。
    {
        let mut state = host_state();
        // 未提交位的写入也绑定本次计划（R30 P1）：旧任务不得在计划作废后
        // 继续占位或建窗。
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Err("C2：建窗截止已过".into());
        }
        if let (Some(generation), Some(nonce)) = (generation, plan_nonce) {
            if state.current != generation
                || !state.activity_alive
                || state.plan_nonce != nonce
                || !(state.recreate_pending && state.recreate_generation == generation)
                || state.uncommitted_build
                || !state.destroy_labels.is_empty()
            {
                return Err("C2：宿主代次、计划或未结注销已变".into());
            }
        }
        state.window_condemned = true;
        state.uncommitted_build = true;
        // 候选与计划校验/在途占位在**同一临界区**登记：超时裁决后 Tao 恢复
        // 执行也不能重新登记一个已作废的候选（R36 P1）。
        state.pending_label = label.to_string();
        state.pending_generation = target_generation;
        state.pending_nonce = plan_nonce.unwrap_or(0);
    }
    #[cfg(target_os = "android")]
    let nav_label = label.clone();
    let window = builder
        // 发布构建入口只可能是打包资产：任何其它导航（外链、地址栏输入、重定向）
        // 在发起前同步否决。dev+devUrl 只放行该开发源（含其前端路由）。
        // 放行的导航会卸载当前文档：先撤销本代页面/文档事实（Windows 没有 Android
        // 的 Started 回调路径），Finished 后必须重新握手（R16 P1-01）。
        .on_navigation(move |url| {
            let allowed = match dev_url.as_ref() {
                Some(dev) => is_dev_navigation(url, dev),
                None => is_entry_url(url),
            };
            if allowed {
                // Android：标签校验、撤销与匹配记录的清除同锁（旧标签的导航
                // 不能撤销新窗口；R33/R36 P1）；Windows 按当前主窗撤销。
                #[cfg(target_os = "android")]
                host_navigation_started_for_label(&nav_label);
                #[cfg(not(target_os = "android"))]
                host_navigation_started();
            }
            allowed
        })
        // 远端内容不在 Tauri 内：window.open 一律拒绝，外链走系统浏览器。
        .on_new_window(|_url, _features| tauri::webview::NewWindowResponse::<R>::Deny)
        // Android：导航开始即撤下本代就绪；只有入口 URL 的 Finished 且回调来自
        // 当前 Activity 登记的同一 WebView 实例才置位（§4.2/§8.21）。加载失败/取消
        // 的完成回调、旧实例晚到的回调、空白首帧都不会放行。Windows 建窗即就绪。
        .on_page_load(|_webview, payload| {
            #[cfg(target_os = "android")]
            {
                match payload.event() {
                    tauri::webview::PageLoadEvent::Started => {
                        android_page_started(_webview.as_ref());
                    }
                    tauri::webview::PageLoadEvent::Finished => {
                        if is_entry_url(payload.url()) {
                            android_page_finished(_webview.as_ref());
                        }
                    }
                }
            }
            #[cfg(not(target_os = "android"))]
            {
                let _ = (_webview, payload);
            }
        })
        .build();
    let window = match window {
        Ok(window) => window,
        Err(e) => {
            clear_pending_main_label(&label);
            let mut state = host_state();
            state.uncommitted_build = false;
            return Err(format!("C2：创建主窗口失败：{e}"));
        }
    };
    // Tauri 的 `CreateWindow` 只在运行时记录底层错误，仍返回 detached 句柄并
    // 注册标签。用一次同步 getter 核对同一运行时 id 是否真实存在（主线程内联
    // 处理，不等待）；失败按建窗失败返回，避免把伪成功标签当窗口（R31 P1）。
    #[cfg(target_os = "android")]
    if window.is_visible().is_err() {
        clear_pending_main_label(&label);
        let mut state = host_state();
        state.uncommitted_build = false;
        return Err("C2：创建主窗口失败：运行时未接受窗口".into());
    }
    // 归属提交到目标代（同一把锁内，并复核重建计划仍属本代）；代次/计划已变 =
    // 建出的窗口不属于任何人，销毁。
    match host_settle_built_window(target_generation, generation.is_some(), plan_nonce, &label) {
        SettleOutcome::Committed | SettleOutcome::Adopted => {}
        SettleOutcome::Retained => return Ok(None),
        SettleOutcome::Rejected => {
            // 状态已在裁决的同一次 HOST 更新里清理；锁外只投递销毁。
            let _ = window.destroy();
            return Err("C2：建窗完成时宿主代次或重建计划已变，窗口已销毁".into());
        }
    }
    MAIN_CREATED.store(true, Ordering::SeqCst);
    // 就绪事件出口：页面完成/GUI 采用可能晚于前端首次拉取免费模型目录；
    // 事件让选择器刷新 entry_supported，避免启动期错误状态一直禁用登录。
    {
        let handle = app.app_handle().clone();
        let _ = ENTRY_READY_NOTIFY.set(std::sync::Arc::new(move || {
            let _ = handle.emit("c2-entry-ready", ());
        }));
    }
    Ok(Some(window))
}

/// 安装 Android 重开执行器（只装一次）。
///
/// 绑定复核计划有两个触发事实：Activity 已登记（`host_activity_ready`）与主窗
/// 已提交（`host_window_created_for`）。两者谁先到都可能，执行器必须先于任一
/// 事实安装，否则先到的会看到「没有计划可执行」而永远丢掉本代复核（R18 P0-01）。
/// Tao 线程内联观测到的运行时窗口状态（自带 oneshot 回执）。
#[cfg(target_os = "android")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum RuntimeWindow {
    /// 管理表有该标签，且运行时接受它（visible 与否都算）。
    Present,
    /// 管理表有该标签，但运行时没有对应 id（被 destroy 后尚未注销）。
    Detached,
    /// 管理表没有该标签（已注销）。
    Absent,
}

/// `None` = 未获观测（Tao 停摆/事件循环关闭/超时），调用方不得据此判丢失。
#[cfg(target_os = "android")]
async fn runtime_window_state<R: tauri::Runtime>(
    handle: tauri::AppHandle<R>,
    label: String,
    budget: std::time::Duration,
) -> Option<RuntimeWindow> {
    let (tx, rx) = tokio::sync::oneshot::channel::<RuntimeWindow>();
    let inner_handle = handle.clone();
    let posted = handle.run_on_main_thread(move || {
        let state = match inner_handle.get_webview_window(&label) {
            None => RuntimeWindow::Absent,
            Some(window) => {
                if window.is_visible().is_ok() {
                    RuntimeWindow::Present
                } else {
                    RuntimeWindow::Detached
                }
            }
        };
        let _ = tx.send(state);
    });
    if posted.is_err() {
        return None;
    }
    match tokio::time::timeout(budget, rx).await {
        Ok(Ok(state)) => Some(state),
        _ => None,
    }
}

/// 同一时刻最多一个 MainPipe 阻塞投递在途（超时任务可能仍在跑）。
#[cfg(target_os = "android")]
static DISPATCH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "android")]
struct DispatchGuard;

#[cfg(target_os = "android")]
impl Drop for DispatchGuard {
    fn drop(&mut self) {
        DISPATCH_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}

/// 在 Java Looper 的 JNI 回调里核对身份、消费补载额度并对同一 WebView 执行
/// reload（R36 P1）。返回是否真的执行。
#[cfg(target_os = "android")]
async fn android_reload_if_missing<R: tauri::Runtime>(
    handle: tauri::AppHandle<R>,
    generation: u64,
    plan_nonce: u64,
    expected_label: String,
    expected_epoch: u64,
) -> bool {
    let Some(window) = main_window_via_tao(handle, expected_label.clone()).await else {
        return false;
    };
    let (tx, rx) = tokio::sync::oneshot::channel::<bool>();
    let tx = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
    let label_for_cb = expected_label.clone();
    let dispatched = window.with_webview(move |platform| {
        platform
            .jni_handle()
            .exec(move |env, _activity, candidate| {
                let identity_ok = {
                    let state = host_state();
                    state.current == generation
                        && state.plan_nonce == plan_nonce
                        && state.activity_alive
                        && state.window_created
                        && state.window_generation == generation
                        && state.main_label == label_for_cb
                        && state.doc_epoch == expected_epoch
                        && !state.page_ready
                        && !state.entry_page_progress
                        && !state.recreate_failed
                        && !state.entry_reload_done
                } && ANDROID_WEBVIEW
                    .lock()
                    .ok()
                    .and_then(|slot| {
                        slot.as_ref().map(|(registered, reference)| {
                            *registered == generation
                                && env
                                    .is_same_object(candidate, reference.as_obj())
                                    .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false);
                let mut reloaded = false;
                if identity_ok {
                    // 对回调拿到的同一个 Java WebView 对象 reload；成功后才消费额度，
                    // 失败清掉挂起的 Java 异常（R37 P1）。
                    match env.call_method(candidate, "reload", "()V", &[]) {
                        Ok(_) => {
                            let mut state = host_state();
                            state.entry_reload_done = true;
                            reloaded = true;
                        }
                        Err(_) => {
                            let _ = env.exception_clear();
                        }
                    }
                }
                if let Some(tx) = tx.lock().ok().and_then(|mut slot| slot.take()) {
                    let _ = tx.send(reloaded);
                }
            });
    });
    if dispatched.is_err() {
        return false;
    }
    match tokio::time::timeout(std::time::Duration::from_secs(2), rx).await {
        Ok(Ok(done)) => done,
        _ => false,
    }
}

/// 在 Java Looper 回调里读取同一已登记 WebView 的加载进度与 URL。
/// `None` = 身份不符/未获观测；`Some((-1, _))` = 进度读取失败。
#[cfg(target_os = "android")]
async fn android_webview_state<R: tauri::Runtime>(
    handle: tauri::AppHandle<R>,
    generation: u64,
    label: String,
) -> Option<(i32, Option<String>)> {
    let window = main_window_via_tao(handle, label).await?;
    let (tx, rx) = tokio::sync::oneshot::channel::<Option<(i32, Option<String>)>>();
    let tx = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
    let dispatched = window.with_webview(move |platform| {
        platform
            .jni_handle()
            .exec(move |env, _activity, candidate| {
                let identity = ANDROID_WEBVIEW
                    .lock()
                    .ok()
                    .and_then(|slot| {
                        slot.as_ref().map(|(registered, reference)| {
                            *registered == generation
                                && env
                                    .is_same_object(candidate, reference.as_obj())
                                    .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false);
                let mut result = None;
                if identity {
                    let progress = match env.call_method(candidate, "getProgress", "()I", &[]) {
                        Ok(value) => value.i().unwrap_or(-1),
                        Err(_) => {
                            let _ = env.exception_clear();
                            -1
                        }
                    };
                    let url =
                        match env.call_method(candidate, "getUrl", "()Ljava/lang/String;", &[]) {
                            Ok(value) => match value.l() {
                                Ok(object) if !object.is_null() => env
                                    .get_string(&jni::objects::JString::from(object))
                                    .ok()
                                    .and_then(|value| value.to_str().ok().map(str::to_string)),
                                _ => None,
                            },
                            Err(_) => {
                                let _ = env.exception_clear();
                                None
                            }
                        };
                    result = Some((progress, url));
                }
                if let Some(tx) = tx.lock().ok().and_then(|mut slot| slot.take()) {
                    let _ = tx.send(result);
                }
            });
    });
    if dispatched.is_err() {
        return None;
    }
    match tokio::time::timeout(std::time::Duration::from_secs(2), rx).await {
        Ok(Ok(state)) => state,
        _ => None,
    }
}

/// 通过 Tao 线程回执取主窗句柄（管理表读取不在异步线程无界阻塞）。
#[cfg(target_os = "android")]
async fn main_window_via_tao<R: tauri::Runtime>(
    handle: tauri::AppHandle<R>,
    label: String,
) -> Option<tauri::WebviewWindow<R>> {
    main_window_via_tao_budget(handle, label, std::time::Duration::from_millis(500)).await
}

#[cfg(target_os = "android")]
async fn main_window_via_tao_budget<R: tauri::Runtime>(
    handle: tauri::AppHandle<R>,
    label: String,
    budget: std::time::Duration,
) -> Option<tauri::WebviewWindow<R>> {
    let (tx, rx) = tokio::sync::oneshot::channel::<Option<tauri::WebviewWindow<R>>>();
    let inner_handle = handle.clone();
    let posted = handle.run_on_main_thread(move || {
        let _ = tx.send(inner_handle.get_webview_window(&label));
    });
    if posted.is_err() {
        return None;
    }
    match tokio::time::timeout(budget, rx).await {
        Ok(Ok(window)) => window,
        _ => None,
    }
}

/// 等待所有待注销标签从管理表消失（仅 Absent 结账），受传入的绝对截止约束。
#[cfg(target_os = "android")]
async fn wait_destroy_labels<R: tauri::Runtime>(
    handle: &tauri::AppHandle<R>,
    generation: u64,
    plan_nonce: u64,
    deadline: std::time::Instant,
) -> bool {
    loop {
        let labels = host_pending_destroy_labels();
        if labels.is_empty() {
            return true;
        }
        if !host_plan_valid(generation, true, plan_nonce) {
            return false;
        }
        let mut remaining = Vec::new();
        for label in labels {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let budget = left.min(std::time::Duration::from_millis(500));
            if budget.is_zero() {
                remaining.push(label);
                continue;
            }
            match runtime_window_state(handle.clone(), label.clone(), budget).await {
                Some(RuntimeWindow::Absent)
                    if host_forget_destroy_label_before(&label, deadline) => {}
                _ => remaining.push(label),
            }
        }
        if remaining.is_empty() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            // 截止后不再做零预算观测：保留账本，由下一次交接复核（R38 P2）。
            return false;
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        tokio::time::sleep(left.min(std::time::Duration::from_millis(100))).await;
    }
}

#[cfg(target_os = "android")]
fn install_recreate_executor<R: tauri::Runtime, M: tauri::Manager<R>>(app: &M) {
    let handle = app.app_handle().clone();
    // 通知出口必须在任何建窗/保留路径之前存在：空档保留的首窗由下一代
    // 接管时不会经过建窗函数的成功出口（R37 P1）。
    let notify_handle = app.app_handle().clone();
    let _ = ENTRY_READY_NOTIFY.set(std::sync::Arc::new(move || {
        let _ = notify_handle.emit("c2-entry-ready", ());
    }));
    let _ = RECREATE_MAIN.set(std::sync::Arc::new(
        move |generation: u64, rebuild: bool, plan_nonce: u64| {
            let handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                if generation == 0 || !host_plan_valid(generation, rebuild, plan_nonce) {
                    tracing::info!(
                        "C2 执行器未启动（计划失效）: gen={generation} rebuild={rebuild} nonce={plan_nonce}"
                    );
                    host_abandon_binding_check(generation, plan_nonce);
                    return;
                }
                tracing::info!(
                    "C2 执行器启动: gen={generation} rebuild={rebuild} nonce={plan_nonce} {}",
                    entry_gate_bits()
                );
                // 本操作建出的窗口实例：失败销毁只按它（R20 P1-01）。non-rebuild 路径
                // 不建窗，保持 None。
                let mut created_window: Option<tauri::WebviewWindow<R>> = None;
                if rebuild {
                    // 已提交窗口（或探针确认被运行时接受的晚到窗口）必须先从 Tauri
                    // 管理表注销（Tao Destroyed）：这是 v20 的旧主窗清理证明。
                    // 从未创建实例的标签不在此列。查询本身也限时，管理表停摆按
                    // 「未获观测」关闭本代，不无限挂住执行器（R32/R33 P1）。
                    let labels_deadline =
                        std::time::Instant::now() + std::time::Duration::from_secs(5);
                    if !wait_destroy_labels(&handle, generation, plan_nonce, labels_deadline).await
                    {
                        if !host_plan_valid(generation, true, plan_nonce) {
                            host_abandon_binding_check(generation, plan_nonce);
                            return;
                        }
                        tracing::error!("C2：旧主窗仍未注销，入口保持关闭");
                        host_recreate_failed(generation, plan_nonce);
                        return;
                    }
                    // MainPipe 屏障：`wry::prelude::dispatch` 把一条 JNI 消息排进
                    // 与 wry `OnDestroy` 同一条有界 FIFO 管道；回调触发即证明旧
                    // Activity 的清理消息已经消费完。建窗排在这个屏障之后，旧清理
                    // 与新窗口（唯一标签）不会互相覆盖处理器。
                    if !wry_main_pipe_barrier(&handle, generation, plan_nonce).await {
                        tracing::error!("C2：同进程重开的 wry 管道屏障超时，入口保持关闭");
                        host_recreate_failed(generation, plan_nonce);
                        return;
                    }
                    if !host_plan_valid(generation, true, plan_nonce) {
                        host_abandon_binding_check(generation, plan_nonce);
                        return;
                    }
                    let build_deadline =
                        std::time::Instant::now() + std::time::Duration::from_secs(8);
                    let mut created: Option<tauri::WebviewWindow<R>> = None;
                    loop {
                        if !host_plan_valid(generation, true, plan_nonce) {
                            host_abandon_binding_check(generation, plan_nonce);
                            return;
                        }
                        let left =
                            build_deadline.saturating_duration_since(std::time::Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        let (created_tx, created_rx) = tokio::sync::oneshot::channel::<
                            Result<Option<tauri::WebviewWindow<R>>, ()>,
                        >();
                        let main_handle = handle.clone();
                        let attempt_deadline = build_deadline;
                        let _ = handle.run_on_main_thread(move || {
                            // 主线程真正建窗前再核一次计划、门禁与截止：排队到截止
                            // 之后的任务不再建窗（R35/R36/R37 P1）。
                            if std::time::Instant::now() >= attempt_deadline
                                || !host_plan_valid(generation, true, plan_nonce)
                            {
                                let _ = created_tx.send(Ok(None));
                                return;
                            }
                            let gate = {
                                let state = host_state();
                                !state.uncommitted_build && state.destroy_labels.is_empty()
                            };
                            if !gate {
                                let _ = created_tx.send(Err(()));
                                return;
                            }
                            let created = create_main_window_impl(
                                &main_handle,
                                true,
                                Some(generation),
                                Some(plan_nonce),
                                Some(attempt_deadline),
                            )
                            .ok()
                            .flatten();
                            let _ = created_tx.send(Ok(created));
                        });
                        match tokio::time::timeout(
                            left.min(std::time::Duration::from_secs(3)),
                            created_rx,
                        )
                        .await
                        {
                            Ok(Ok(Err(()))) => {
                                // 门禁拒绝：在本次计划截止内等旧构建/未结注销收尾。
                                if !wait_destroy_labels(
                                    &handle,
                                    generation,
                                    plan_nonce,
                                    build_deadline,
                                )
                                .await
                                {
                                    break;
                                }
                                let left = build_deadline
                                    .saturating_duration_since(std::time::Instant::now());
                                tokio::time::sleep(left.min(std::time::Duration::from_millis(100)))
                                    .await;
                                continue;
                            }
                            Ok(Ok(Ok(Some(window)))) => {
                                if host_plan_valid_before(
                                    generation,
                                    true,
                                    plan_nonce,
                                    build_deadline,
                                ) {
                                    created = Some(window);
                                }
                                break;
                            }
                            Ok(Ok(Ok(None))) => break,
                            _ => break,
                        }
                    }
                    if created.is_none() && host_window_owned_by(generation) {
                        // 只对「归属已提交、回执未确认」的尝试做宽限取柄；每轮核对
                        // 原计划，取柄用剩余预算，截止后不再接受（R21/R37/R38 P2）。
                        let grace_deadline =
                            std::time::Instant::now() + std::time::Duration::from_millis(1500);
                        while std::time::Instant::now() < grace_deadline {
                            if !host_plan_valid(generation, true, plan_nonce) {
                                break;
                            }
                            let left =
                                grace_deadline.saturating_duration_since(std::time::Instant::now());
                            if left.is_zero() {
                                break;
                            }
                            if let Some(window) = main_window_via_tao_budget(
                                handle.clone(),
                                main_label(),
                                left.min(std::time::Duration::from_millis(500)),
                            )
                            .await
                            {
                                if host_grace_accept(generation, plan_nonce, grace_deadline) {
                                    created = Some(window);
                                    break;
                                }
                            }
                            let left =
                                grace_deadline.saturating_duration_since(std::time::Instant::now());
                            tokio::time::sleep(left.min(std::time::Duration::from_millis(50)))
                                .await;
                        }
                    }
                    created_window = match created {
                        Some(window) => Some(window),
                        None => {
                            // 回执超时：提交与失败在同一把锁内裁决（R31 P1）。
                            match host_recreate_timeout(generation, plan_nonce) {
                                Some(true) => {
                                    tracing::warn!("C2：建窗回执超时但窗口已提交，继续绑定核对");
                                    None
                                }
                                Some(false) => {
                                    tracing::error!("C2：同进程重开建窗失败或超时，入口保持关闭");
                                    return;
                                }
                                None => return,
                            }
                        }
                    };
                }
                // 本代 JNI 绑定核对：一次 MainPipe 往返必须带回非空 Activity 与
                // WebView，且 WebView 与 Kotlin 登记的本代实例同一。旧代理已被
                // 清掉时 wry 会传两个 null，这里必须拒绝（R17 P0-01）。
                if !android_verify_window_binding(handle.clone(), generation, rebuild, plan_nonce)
                    .await
                    || !host_window_pipe_verified(generation, plan_nonce)
                {
                    // 配置重建：窗口仍在时绑定失败可能只是暂态（继续失败就关闭本代，
                    // 不破坏保留窗）；窗口确实丢失，或管理表只剩 detached 伪成功条目
                    //（运行时无对应 id）时走一次完整重建（R25/R31 P1）。
                    if !rebuild {
                        // Tao 线程内联查管理表，自带回执；只有「管理表已无此标签」
                        // 才判丢失。detached（运行时无 id 但标签仍在）/未知都不据此
                        // 另建窗口（R34 P1/P2）。
                        let absent = matches!(
                            runtime_window_state(
                                handle.clone(),
                                main_label(),
                                std::time::Duration::from_millis(500),
                            )
                            .await,
                            Some(RuntimeWindow::Absent)
                        );
                        if absent && host_restart_as_rebuild(generation, plan_nonce) {
                            tracing::warn!("C2：配置重建窗口已丢失，改走一次完整重建");
                            return;
                        }
                    }
                    tracing::error!("C2：同进程重开的本代 JNI 绑定核对失败，入口保持关闭");
                    if rebuild {
                        if created_window.is_none() {
                            // 回执超时但已提交的窗口：按标签取回实例，仍按本代归属核对。
                            let owned = {
                                let state = host_state();
                                state.current == generation
                                    && state.window_created
                                    && state.window_generation == generation
                            };
                            if owned {
                                created_window =
                                    main_window_via_tao(handle.clone(), main_label()).await;
                            }
                        }
                        if let Some(window) = created_window.take() {
                            // 只按**本操作建出的实例**销毁，不看执行时的归属位：失败路径
                            // 的 `host_recreate_failed` 会先清所有权，按归属判断会跳过
                            // 销毁、把窗口留成无主（R22 P1-01）。回执超时/失败都算「未确认」。
                            let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<u8>();
                            let _ = handle.run_on_main_thread(move || {
                                let code = if host_condemn_owned_window(generation, plan_nonce)
                                    .is_some()
                                {
                                    if window.destroy().is_ok() {
                                        1
                                    } else {
                                        0
                                    }
                                } else {
                                    // 新代已接管同一 Rust 窗口：旧任务不得销毁它
                                    //（R23 P1-01.2）。
                                    2
                                };
                                // 先做销毁判定，再清本代状态（避免清位后闭包看不到归属）。
                                host_recreate_failed(generation, plan_nonce);
                                let _ = ack_tx.send(code);
                            });
                            let code =
                                tokio::time::timeout(std::time::Duration::from_secs(4), ack_rx)
                                    .await
                                    .ok()
                                    .and_then(Result::ok);
                            match code {
                                Some(2) => {
                                    tracing::warn!("C2：重建失败，窗口已被新代接管，跳过销毁");
                                    host_recreate_failed(generation, plan_nonce);
                                    return;
                                }
                                Some(1) => {}
                                _ => {
                                    host_mark_destroy_unconfirmed(generation, plan_nonce);
                                    tracing::error!("C2：重建失败后窗口销毁未确认，入口保持关闭");
                                    host_recreate_failed(generation, plan_nonce);
                                    return;
                                }
                            }
                        }
                    }
                    host_recreate_failed(generation, plan_nonce);
                    return;
                }
                if !host_recreate_completed(generation, plan_nonce) {
                    tracing::error!("C2：同进程重开的完成提交失败（代次已变），入口保持关闭");
                    host_recreate_failed(generation, plan_nonce);
                    return;
                }
                // 首航事件可能在 Tauri/wry 完成登记前已发出并丢失：绑定已确认后
                // 先给正常首航一个收尾窗口；仍缺页面或挑战才补一次入口加载
                //（每代最多一次，且在提交后的窗口身份上消费额度；R35 P1）。
                #[cfg(target_os = "android")]
                {
                    for _ in 0..40 {
                        if host_page_or_doc_current(generation) {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                    if !host_window_identity_valid(generation, plan_nonce) {
                        host_abandon_binding_check(generation, plan_nonce);
                        return;
                    }
                    if !host_page_or_doc_current(generation) {
                        let (page_ready, target, epoch, progress) = {
                            let state = host_state();
                            (
                                state.page_ready,
                                state.main_label.clone(),
                                state.doc_epoch,
                                state.entry_page_progress,
                            )
                        };
                        // 从同一已登记 Java WebView 取进度/URL（自带实例核对与回执）。
                        // Started 已到但 Finished 丢失：同实例/同代/同 epoch 下做有界
                        // 复采样，只有进度 100% + 入口 URL 才补记完成（R38/R39 P1）。
                        let mut probed = None;
                        let mut finished_recovered = false;
                        if !page_ready && progress {
                            for _ in 0..3 {
                                probed = android_webview_state(
                                    handle.clone(),
                                    generation,
                                    target.clone(),
                                )
                                .await;
                                if let Some((value, Some(url))) = probed.as_ref() {
                                    if *value >= 100 && is_entry_url_str(url) {
                                        host_page_ready_for_label(generation, &target, epoch);
                                        finished_recovered = true;
                                        break;
                                    }
                                }
                                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                            }
                        } else {
                            probed =
                                android_webview_state(handle.clone(), generation, target.clone())
                                    .await;
                        }
                        let probed_url = probed.as_ref().and_then(|(_, url)| url.clone());
                        let page_ready_now = page_ready || finished_recovered;
                        let doc_missing =
                            !crate::web_commands::trusted_document_is_current(&target, epoch);
                        if page_ready_now && doc_missing {
                            // 先校验实例/URL/挑战仍缺失，再消费额度并注入（R37/R38 P1）。
                            let url_ok = probed_url.clone().filter(|url| is_entry_url_str(url));
                            if let (Some(url), Some(window)) = (
                                url_ok,
                                main_window_via_tao(handle.clone(), target.clone()).await,
                            ) {
                                let slot = {
                                    let mut state = host_state();
                                    if state.current == generation
                                        && state.plan_nonce == plan_nonce
                                        && state.activity_alive
                                        && state.window_created
                                        && state.window_generation == generation
                                        && state.main_label == target
                                        && state.doc_epoch == epoch
                                        && !state.entry_reload_done
                                    {
                                        state.entry_reload_done = true;
                                        true
                                    } else {
                                        false
                                    }
                                };
                                if slot {
                                    tracing::warn!("C2：首航挑战缺失，绑定确认后补一次注入");
                                    let registered = crate::web_commands::mark_trusted_document(
                                        window.as_ref(),
                                        Some(&url),
                                        Some(epoch),
                                        true,
                                    );
                                    if registered {
                                        crate::c2_entry::notify_entry_state_changed();
                                    }
                                }
                            }
                        } else if !page_ready_now && !progress {
                            tracing::warn!("C2：首航页面缺失，绑定确认后补一次入口加载");
                            let _ = android_reload_if_missing(
                                handle.clone(),
                                generation,
                                plan_nonce,
                                target,
                                epoch,
                            )
                            .await;
                        }
                    }
                }
            });
        },
    ));
}

/// wry MainPipe FIFO 屏障（Android）：消息与 wry 的 `OnDestroy` 同管道同顺序。
/// 每次探测还带回「当前代理里的 WebView 是否仍是旧实例」：拿到旧对象 = 清理尚未
/// 发生，继续排在它后面探测；拿到不同对象/空 = 旧代已从代理表移除。这样回执
/// 对应的是实际退出的旧 Activity，而不只是队列为空（R19 P1-01）。
///
/// wry 的 `dispatch` 只选代理表第一个 Activity：旧代理若仍在，它会被优先选中并
/// 带回旧 WebView（身份比较为「未清理」继续等）；调用前已等到 Rust 主窗注销
/// （Activity onDestroy 才移除窗口），所以「先选中新代理」只发生在旧代理已随
/// destroy 清掉之后（R20 P1-01）。
/// `first_activity_id` 取不到 Activity 时 wry 会 panic——用 catch_unwind 兜住。
#[cfg(target_os = "android")]
async fn wry_main_pipe_barrier<R: tauri::Runtime>(
    _handle: &tauri::AppHandle<R>,
    generation: u64,
    plan_nonce: u64,
) -> bool {
    // 整个屏障阶段的总截止（Java 回执 + 投递/重试），防止慢代理阻塞无限拖延。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    // 等 Java 侧回执：MainActivity 在 `super.onDestroy()` 返回后才上报旧代已销毁
    //（wry 在该返回前同步把旧 `OnDestroy` 入 MainPipe）。不能只用 Tao 主线程
    // 往返——Tao 的事件循环与 Java Looper 是不同线程（R24 P0-01）。
    let target = {
        let state = host_state();
        state.barrier_wait_generation
    };
    if target != 0 {
        let mut seen = false;
        for _ in 0..60 {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            if java_destroyed(target) {
                seen = true;
                break;
            }
            if !host_plan_valid(generation, true, plan_nonce) {
                return false;
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            tokio::time::sleep(left.min(std::time::Duration::from_millis(50))).await;
        }
        if !seen || std::time::Instant::now() >= deadline {
            return false;
        }
    }
    if std::time::Instant::now() >= deadline || !host_plan_valid(generation, true, plan_nonce) {
        return false;
    }
    // 单一探测：回调触发 = 管道里排在它之前的消息（含旧 OnDestroy 清理）都已消费。
    // 新 Activity 可能尚未装入 wry 代理表，此时 `dispatch` 会 panic：等它登记后
    // 重试，而不是立即关闭本代（R30 P1）。
    for _ in 0..40 {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        if !host_plan_valid(generation, true, plan_nonce) {
            return false;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let budget = remaining.min(std::time::Duration::from_secs(2));
        if budget.is_zero() {
            return false;
        }
        // 跨代在途投递最多一个：前一个超时阻塞任务未返回时，新计划快速失败
        //（R35 P2）。
        if DISPATCH_IN_FLIGHT.swap(true, Ordering::SeqCst) {
            return false;
        }
        let (tx, rx) = tokio::sync::oneshot::channel::<bool>();
        let tx = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
        let dispatch_deadline = deadline;
        // `dispatch` 可能同步阻塞在满的 MainPipe 上：放到阻塞线程并按剩余预算
        // 限时；发送受阻即失败，不无限占住执行器（R32/R35 P1/P2）。
        match tokio::time::timeout(
            budget,
            tokio::task::spawn_blocking(move || {
                let _guard = DispatchGuard;
                // 阻塞池排队可能拖到截止之后：真正投递前再核一次总截止。
                if !host_plan_valid_before(generation, true, plan_nonce, dispatch_deadline) {
                    return false;
                }
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    wry::prelude::dispatch(move |_env, _activity, _webview| {
                        if let Some(tx) = tx.lock().ok().and_then(|mut slot| slot.take()) {
                            let _ = tx.send(true);
                        }
                    });
                }))
                .is_ok()
            }),
        )
        .await
        {
            Ok(Ok(true)) => {}
            // catch_unwind 内 panic（代理表为空）或 JoinError：可重试。
            Ok(Ok(false)) | Ok(Err(_)) => {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                tokio::time::sleep(left.min(std::time::Duration::from_millis(100))).await;
                continue;
            }
            // 发送阻塞在满队列：阻塞任务仍持有 in-flight 位，后续计划快速失败。
            Err(_) => return false,
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let budget = remaining.min(std::time::Duration::from_secs(2));
        if budget.is_zero() {
            return false;
        }
        return match tokio::time::timeout(budget, rx).await {
            Ok(Ok(true)) => {
                // 成功也必须在总截止内，且本代计划仍有效（R35 P2）。
                if !host_plan_valid_before(generation, true, plan_nonce, deadline) {
                    return false;
                }
                true
            }
            _ => false,
        };
    }
    false
}

/// Android：核验当前 main 的 JNI 绑定（非空 Activity/WebView + 实例同一）。
/// WebView 的 Java 侧创建可能晚于 MainPipe 消息处理，按短退避重试若干次。
/// Android：页面事件（Started/Finished）的宿主身份门（R22 P1-02）。只有 wry
/// 当前选中的 WebView 就是本代登记实例时才允许改受信文档状态；取不到回执 /
/// 实例不符一律 false（旧 Activity 晚到的回调不能清空或覆盖新文档）。
#[cfg(target_os = "android")]
pub async fn android_page_event_is_current<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    expected_epoch: u64,
) -> bool {
    let webview = webview.clone();
    let generation = host_generation();
    // 每次探测都重新派发（R24 P1）：不能对已完成的 oneshot 复用 poll；
    // 回执断开立即结束，仍属当前文档的暂态超时才有界重试。
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        // 重试期间开始了新导航/换代：本次事件已失效（R26 P1）。
        if host_doc_epoch() != expected_epoch {
            return false;
        }
        let (tx, rx) = tokio::sync::oneshot::channel::<bool>();
        let tx = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
        let dispatched = webview.clone().with_webview(move |platform| {
            platform
                .jni_handle()
                .exec(move |env, _activity, candidate| {
                    let matches = !candidate.is_null()
                        && ANDROID_WEBVIEW
                            .lock()
                            .ok()
                            .and_then(|slot| {
                                slot.as_ref().map(|(registered, reference)| {
                                    *registered == generation
                                        && env
                                            .is_same_object(candidate, reference.as_obj())
                                            .unwrap_or(false)
                                })
                            })
                            .unwrap_or(false);
                    if let Some(tx) = tx.lock().ok().and_then(|mut slot| slot.take()) {
                        let _ = tx.send(matches);
                    }
                });
        });
        if dispatched.is_err() {
            return false;
        }
        match tokio::time::timeout(std::time::Duration::from_secs(2), rx).await {
            Ok(Ok(matches)) => return matches,
            Ok(Err(_)) => return false,
            Err(_) => {}
        }
    }
    false
}

#[cfg(target_os = "android")]
async fn android_verify_window_binding<R: tauri::Runtime>(
    handle: tauri::AppHandle<R>,
    generation: u64,
    rebuild: bool,
    plan_nonce: u64,
) -> bool {
    for attempt in 0..6 {
        // 重试期间计划可能失效（换代/超时/旧任务）：不要再为空计划探测。
        if !host_plan_valid(generation, rebuild, plan_nonce) {
            return false;
        }
        if probe_window_binding(handle.clone(), generation).await {
            return true;
        }
        if attempt < 5 {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }
    false
}

#[cfg(target_os = "android")]
async fn probe_window_binding<R: tauri::Runtime>(
    handle: tauri::AppHandle<R>,
    generation: u64,
) -> bool {
    let Some(window) = main_window_via_tao(handle.clone(), main_label()).await else {
        return false;
    };
    let webview = window.as_ref().clone();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<bool>();
    let ready_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(ready_tx)));
    let dispatched = webview.with_webview(move |platform| {
        let ready_tx = ready_tx.clone();
        platform.jni_handle().exec(move |env, activity, webview| {
            let both_non_null = !activity.is_null() && !webview.is_null();
            let same_instance = both_non_null
                && ANDROID_WEBVIEW
                    .lock()
                    .ok()
                    .and_then(|slot| {
                        slot.as_ref().map(|(registered_generation, reference)| {
                            *registered_generation == generation
                                && env
                                    .is_same_object(webview, reference.as_obj())
                                    .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false);
            if let Some(ready_tx) = ready_tx.lock().ok().and_then(|mut slot| slot.take()) {
                let _ = ready_tx.send(both_non_null && same_instance);
            }
        });
    });
    if dispatched.is_err() {
        return false;
    }
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), ready_rx).await,
        Ok(Ok(true))
    )
}

/// 22 个敏感 IPC 的统一门禁。
///
/// 失败一律返回 `unsupported`，调用方必须在任何持久副作用之前调用。调用方身份
/// 来自 Tauri 注入的 `Webview`（不是前端参数）：必须是宿主创建的唯一主窗口的
/// 主 WebView（label 与所属窗口双重核对），且当前文档是打包入口。
/// `webview_windows()` 只作审计——Activity 重建的正常过渡可能瞬时看到多个条目，
/// 不能让它变成误杀来源；调用方绑定已经排除了 child webview 借道。
pub fn require_entry(webview: &tauri::Webview) -> Result<(), String> {
    let Some(main) = entry_window_label() else {
        return Err("unsupported：主窗口尚未提交".into());
    };
    if webview.label() != main || webview.window().label() != main {
        return Err("unsupported：该操作仅允许主窗口调用".into());
    }
    if !MAIN_CREATED.load(Ordering::SeqCst) || CONFIG_ANOMALY.load(Ordering::SeqCst) {
        return Err("unsupported：主窗口未由宿主创建或配置异常".into());
    }
    if cfg!(debug_assertions) || tauri::is_dev() {
        return Err("unsupported：仅发布构建可用".into());
    }
    if !platform_enabled() {
        return Err("unsupported：当前平台未开放网页模型入口".into());
    }
    // 与展示面同一个准入出口：GUI 装配失败、debuggable、配置异常、重建失败等
    // Closed 事实在这里同样生效（R17 P1-02）。
    if !matches!(entry_admission(), HostAdmission::Ready(_)) {
        return Err("unsupported：宿主尚未就绪".into());
    }
    let config = webview.app_handle().config();
    if !csp_allows_entry(config) {
        return Err("unsupported：当前运行环境无法强制禁止子帧".into());
    }
    // 审计：多条目只提示，不据此拒绝对调用方已绑定的请求。
    let windows = webview.app_handle().webview_windows().len();
    if windows != 1 {
        tracing::warn!(windows, "C2：检测到多个 Tauri 窗口（审计）");
    }
    // URL 查询失败是暂态（不是「永久关闭」）：报 pending 让前端有限重试，
    // 不能因此停止监听状态事件（R21 P1-02）。
    let url = webview
        .url()
        .map_err(|_| "pending：无法确认调用文档来源".to_string())?;
    if !is_entry_url(&url) {
        return Err("unsupported：调用方不是打包入口文档".into());
    }
    Ok(())
}

/// 启动重投是否允许向 runtime 派发用户 Web 发送。
///
/// 阶段/平台关闭、debug、配置异常、宿主未就绪时一律不允许：旧票按会话 CAS 收口，
/// 绝不把票投给 runtime（无入口时外发等于绕过隔离）。
#[cfg_attr(not(test), allow(dead_code))]
pub fn replay_dispatch_allowed() -> bool {
    matches!(entry_admission(), HostAdmission::Ready(_))
}

/// 仅供测试/诊断：当前门禁状态。
#[cfg(test)]
#[allow(dead_code)]
pub fn gate_state() -> (bool, bool, bool, bool) {
    (
        MAIN_CREATED.load(Ordering::SeqCst),
        CONFIG_ANOMALY.load(Ordering::SeqCst),
        host_ready(),
        platform_enabled(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> tauri::Url {
        tauri::Url::parse(s).expect("parse")
    }

    #[test]
    fn entry_url_accepts_only_packaged_entry() {
        assert!(is_entry_url(&url("http://tauri.localhost/index.html")));
        assert!(is_entry_url(&url("https://tauri.localhost/index.html")));
        assert!(is_entry_url(&url("http://tauri.localhost/")));
        assert!(is_entry_url(&url(
            "http://tauri.localhost/index.html#/chat"
        )));
        assert!(!is_entry_url(&url("http://tauri.localhost/other.html")));
        assert!(!is_entry_url(&url("http://tauri.localhost/index.html?x=1")));
        assert!(!is_entry_url(&url(
            "http://tauri.localhost:8080/index.html"
        )));
        assert!(!is_entry_url(&url("http://example.com/index.html")));
        assert!(!is_entry_url(&url("file:///C:/index.html")));
        assert!(!is_entry_url(&url("tauri://localhost/index.html")));
    }

    #[test]
    fn dev_navigation_allows_only_the_dev_origin() {
        let dev = url("http://localhost:1420/");
        assert!(is_dev_navigation(
            &url("http://localhost:1420/index.html"),
            &dev
        ));
        assert!(is_dev_navigation(
            &url("http://localhost:1420/chat/1"),
            &dev
        ));
        assert!(!is_dev_navigation(&url("http://localhost:1421/"), &dev));
        assert!(!is_dev_navigation(&url("http://127.0.0.1:1420/"), &dev));
        assert!(!is_dev_navigation(&url("https://localhost:1420/"), &dev));
        assert!(!is_dev_navigation(&url("http://tauri.localhost/"), &dev));
    }

    #[test]
    fn csp_must_forbid_frames_and_objects() {
        use tauri::utils::config::Csp;
        let policy = Csp::Policy;
        assert!(c2_guard::assert_entry_csp(None).is_err());
        assert!(c2_guard::assert_entry_csp(Some(&policy(
            "default-src 'self'; frame-src 'none'; object-src 'none'".into()
        )))
        .is_ok());
        assert!(c2_guard::assert_entry_csp(Some(&policy(
            "default-src 'self'; frame-src 'none'; child-src 'none'; object-src 'none'".into()
        )))
        .is_ok());
        assert!(c2_guard::assert_entry_csp(Some(&policy(
            "default-src 'self'; object-src 'none'".into()
        )))
        .is_err());
        assert!(c2_guard::assert_entry_csp(Some(&policy(
            "default-src 'self'; frame-src 'self'; object-src 'none'".into()
        )))
        .is_err());
        assert!(c2_guard::assert_entry_csp(Some(&policy(
            "default-src 'self'; frame-src 'none'; child-src 'self'; object-src 'none'".into()
        )))
        .is_err());
        // 重复指令（大小写不敏感）按 map 语义拒绝。
        assert!(c2_guard::assert_entry_csp(Some(&policy(
            "frame-src 'none'; object-src 'none'; Frame-Src *".into()
        )))
        .is_err());
    }

    #[test]
    fn current_stage_matches_platform_policy() {
        // 阶段位与平台映射必须一致：0 全关；1 只开 Windows；2 开 Windows+Android。
        match C2_STAGE {
            0 => assert!(!platform_enabled()),
            1 => assert_eq!(platform_enabled(), cfg!(windows)),
            2 => assert_eq!(
                platform_enabled(),
                cfg!(windows) || cfg!(target_os = "android")
            ),
            other => panic!("未知阶段位 {other}"),
        }
        // 单测进程没有宿主主窗口：无论阶段位如何都不应视为就绪。
        assert!(!replay_dispatch_allowed());
    }
}
