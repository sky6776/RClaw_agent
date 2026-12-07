//! rclaw-runtime：编排层。
//!
//! 把 store / llm / tools 组装成可运行的 agent：
//! - [`context`]：系统提示构建；
//! - [`AgentLoop`]：ReAct 主循环；
//! - [`CronService`] / [`Heartbeat`]：作为 inbound 生产者的后台服务。
//!
//! 顶层二进制（rclaw-cli）负责装配这些组件并 spawn 任务。

pub mod agent_loop;
pub mod agent_tools;
pub mod background_wake;
pub mod bots;
pub mod context;
pub mod cron;
pub(crate) mod dynamic_tools;
pub mod heartbeat;
pub mod options;
pub mod session_handoff;
pub mod slash;
pub mod thinking;
pub mod turn;
pub mod web_models;

pub use agent_loop::{AgentLoop, ForkHandle, SessionLifecycle};
pub use agent_tools::{
    plan_is_active, plan_pause_key, AgentCancelTool, AgentResumeTool, AgentStatusTool,
    AgentToolRuntime, AgentWaitTool, ClaudeAgentTool, ExecutionUpdate, ExecutionUsage, PlanRunTool,
    SendMessageTool, TaskCreateTool, TaskGetTool, TaskListTool, TaskUpdateTool, TeamCreateTool,
    TeamDeleteTool, EXECUTION_INBOX_MESSAGE_MAX_CHARS, SUBAGENT_CHANNEL,
};
pub use bots::{
    bot_inbox_chat_id, chat_key, group_member_chat_id, sanitize_control_frames, BotRegistry,
    BotRouter, BotTurnCtx, HandoffError, HandoffOutcome, MessageAgentTool, BOT_CHANNEL,
    HANDOFF_MAX_CHAIN, HANDOFF_MESSAGE_MAX_CHARS, HANDOFF_REPLY_TIMEOUT_SECS,
};
pub use context::{
    build_bot_system_prompt, build_bot_system_prompt_with, build_dynamic_context_snapshot,
    build_system_prompt, build_system_prompt_for_tools, build_system_prompt_with,
    clear_soul_enabled, set_soul_enabled, turn_context_suffix, DynamicContextSnapshot, HostKind,
};
pub use cron::CronService;
pub use heartbeat::Heartbeat;
pub use options::AgentOptions;
pub use slash::{CommandOutcome, SelectionIdentity, SessionRoute, SlashRegistry};
pub use thinking::{LlmState, ModelOption, ModelState, ThinkingOption, ThinkingState};
pub use turn::tool_events::{
    brief_input, ToolBatchBegun, ToolBatchFinished, ToolCallBegun, ToolCallFinished,
};
pub use turn::{
    estimate_context_usage, CleanupGuard, ContextUsageSnapshot, ForkChatOutcome, MergeGuard,
    SyncControl, TurnKey, TurnManager, TurnObserver,
};

pub use background_wake::BackgroundWaker;

/// C2（§4.2/§8.16）：启动重投消息的「宿主仍就绪」复核钩子。桌面/APK 宿主在进程
/// 启动时安装；runtime 在领取票据与首次 provider 动作前各复核一次。未安装
/// （CLI/单测）按就绪处理——CLI 没有入口门禁，重投语义由既有见证保证。
static REPLAY_ENTRY_CHECK: std::sync::OnceLock<
    std::sync::Arc<dyn Fn(Option<u64>) -> bool + Send + Sync>,
> = std::sync::OnceLock::new();

/// 安装重投宿主就绪复核（只安装一次；后续调用忽略）。参数是消息投递时的准入代次：
/// 宿主必须仍是**同一代**才放行（跨过已完成的换代不能用「现在又 ready 了」放行）。
pub fn set_replay_entry_check(check: std::sync::Arc<dyn Fn(Option<u64>) -> bool + Send + Sync>) {
    let _ = REPLAY_ENTRY_CHECK.set(check);
}

/// 重投消息当前是否仍允许派发。
pub fn replay_entry_open(generation: Option<u64>) -> bool {
    match REPLAY_ENTRY_CHECK.get() {
        Some(check) => check(generation),
        // 没有安装宿主复核钩子：只有「无入口代次」的 CLI/单测重投可以继续
        //（CLI 没有入口门禁）。带代次的消息一定来自桌面/APK 投放，缺钩子时
        // 必须 fail closed（R17 P1-02）——否则一次装配遗漏就会把旧票投给没有
        // 入口证明的进程。
        None => generation.is_none(),
    }
}

/// inbound 方向发送端类型（channel/cron/heartbeat → agent loop）。
pub type InboundSender = tokio::sync::mpsc::Sender<rclaw_core::BusMessage>;

/// Crate 版本(关于页「版本信息」用)。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
