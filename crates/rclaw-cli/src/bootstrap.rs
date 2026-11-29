//! 核心组件装配：config → provider → 工具注册表 → AgentOptions → cron → slash。
//!
//! 从 `main.rs` 抽出（原 4-6.6 段），供两个二进制共用：
//! - `rclaw-cli`：console / weixin / napcat 通道 + dispatcher；
//! - `rclaw-desktop`：Tauri 桌面壳（desktop 虚拟通道 + Web 事件桥）。
//!
//! 通道接线与进程生命周期在两个二进制里各自保留——它们的通道集合、日志初始化
//! 时机与常驻方式不同；共享的是「与通道无关」的核心组件。

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use anyhow::{Context as _, Result};

use rclaw_core::RuntimeChannelInfo;
use rclaw_llm::{Provider, SwappableProvider};
use rclaw_runtime::{
    AgentCancelTool, AgentOptions, AgentResumeTool, AgentStatusTool, AgentToolRuntime,
    AgentWaitTool, BotRegistry, ClaudeAgentTool, MessageAgentTool, PlanRunTool, SendMessageTool,
    SlashRegistry, TaskCreateTool, TaskGetTool, TaskListTool, TaskUpdateTool, TeamCreateTool,
    TeamDeleteTool,
};
use rclaw_store::fs::Layout;
use rclaw_store::memory::MemoryStore;
use rclaw_store::session::SessionStore;
use rclaw_tools::{
    CronController, DeepSeekBackend, DoubaoBackend, MemoryTool, ProviderSearchTool, ReaderBackend,
    SearchBackend, SessionSearchTool, SkillListTool, SkillManageTool, SkillUsageStore,
    TavilyClient, TavilyExtract, ToolRegistry, WebSearch, WebSearchControl, WxbotChatHistoryTool,
    WxbotChatListTool, WxbotMessageSearchTool, ZhipuBackend,
};

use crate::config::Config;

/// 同根不变量判定：宿主上报的 `RuntimeChannelInfo.media_dir`（Some 时）必须与
/// bootstrap 从 layout.base 派生的媒体目录字符串一致。None（未启用媒体）放行。
/// 抽成独立函数让单测可覆盖（debug_assert 在 release 编译掉）。
fn media_dir_consistent(channel_media_dir: Option<&str>, derived_media_dir: &str) -> bool {
    match channel_media_dir {
        None => true,
        Some(m) => m == derived_media_dir,
    }
}

/// 存储布局准备：建目录 + 安装技能仓库 Manifest。
///
/// 必须先于日志初始化（日志默认写入 `agent/logs`）。CLI 与桌面版共用。
pub fn prepare_storage(cfg: &Config) -> Result<Layout> {
    let layout = Layout::new(&cfg.agent.base_dir);
    rclaw_store::fs::init_layout(&layout)
        .with_context(|| format!("初始化存储布局失败: {}", layout.base.display()))?;
    SkillUsageStore::new(layout.skills_dir.clone())
        .install_repository_manifest()
        .map_err(anyhow::Error::msg)?;
    // SOUL 人格库：物化内置人格 + 播种默认人格。失败不阻断启动（人格缺失只会
    // 让 system prompt 少一段，比启动失败轻）；但必须留日志便于排查。
    match rclaw_store::soul::prepare_souls(&layout) {
        Ok(report) => {
            if !report.written.is_empty() || report.seeded_default || !report.preserved.is_empty() {
                tracing::info!(
                    written = ?report.written,
                    preserved_user_edited = ?report.preserved,
                    seeded_default = report.seeded_default,
                    "SOUL 人格库已就绪"
                );
            }
        }
        Err(error) => tracing::warn!("SOUL 人格库准备失败（继续启动）: {error}"),
    }
    Ok(layout)
}

/// 与通道无关的核心组件集合。
///
/// `_mcp_manager` 必须存活到进程结束（MCP 子进程由它托管），故以字段形式持有。
pub struct CoreComponents {
    /// 热切换 provider 句柄（`/llmodel` 斜杠命令持久化目标）。
    pub hot: Arc<SwappableProvider>,
    /// agent loop 使用的 provider（即 `hot` 的 trait 对象形态）。
    pub provider: Arc<dyn Provider>,
    pub session: SessionStore,
    pub memory: MemoryStore,
    pub layout: Layout,
    pub tools: Arc<ToolRegistry>,
    pub opts: AgentOptions,
    pub cron: Arc<CronController>,
    pub slash: Arc<SlashRegistry>,
    /// 多 agent 工具运行时句柄（桌面版「Agent 状态」面板读取后台执行快照）。
    pub agent_runtime: AgentToolRuntime,
    /// Bot Mode：bot 注册表（persona / 花名册 / 每 bot 记忆）。
    pub bots: Arc<BotRegistry>,
    /// Bot Mode：BotRouter 延迟回填句柄——工具注册发生在装配期，
    /// 而 router 需要 inbound 发送端（二进制建总线后 set）。
    pub bot_router_slot: Arc<OnceLock<Arc<rclaw_runtime::BotRouter>>>,
    /// 评审专用辅助 provider（`[llm] review_provider`，缺省 None = 复用主 provider）。
    pub review_provider: Option<Arc<dyn Provider>>,
    #[allow(dead_code)]
    pub web_search_control: Option<Arc<WebSearchControl>>,
    pub _mcp_manager: Option<Arc<rclaw_tools::mcp::McpManager>>,
    /// 多端同步：宿主建出 `AgentLoop` 之后用 [`crate::sync::SyncSeed::attach`] 接上
    /// （在 `run()` 之前）。同步没开时接上的只是一个空句柄。
    pub sync: crate::sync::SyncSeed,
}

/// 装配全部核心组件。
///
/// - `layout`：[`prepare_storage`] 的返回值（调用方已完成目录初始化）；
/// - `channel_info`：由各二进制按自己的通道集合构造（桌面版只有 desktop 虚拟通道）；
/// - `slash_config_path`：`/llmodel` 持久化目标（CLI 为 cwd 的 `rclaw.toml`，
///   桌面版为用户数据目录下的 `rclaw.toml`）。
///
/// 行为保真说明：`main.rs` 原实现给 [`AgentToolRuntime`] 传的是「精简 opts」
///（stream/daemon/verify_candidate_patches，其余取默认），给 AgentLoop 传「完整 opts」
///（压缩预算派生等）。子 agent 不做历史压缩，所以压缩相关差异无影响；但 ZCode 移植的
/// 子代理选项（`background_wake_*`、`subagent_auto_background`、`subagent_request_stagger`、
/// `plan_escalation_wait_secs`）只被 AgentToolRuntime 读取——目前没有 toml 配置项、两边
/// 都是默认值；将来若接入配置，必须写进 `runtime_opts`，写进 AgentLoop 的 `opts` 不会
/// 生效。`recent_days` 两边都读（TurnManager 的推理尾部 / 摘要 / `/context`，与子代理的
/// 近期笔记注入），接入配置时必须两份 opts 都写。
pub async fn assemble_core(
    cfg: &Config,
    layout: &Layout,
    channel_info: &RuntimeChannelInfo,
    daemon: bool,
    slash_config_path: PathBuf,
) -> Result<CoreComponents> {
    assemble_core_with(cfg, layout, channel_info, daemon, slash_config_path, |_| {}).await
}

/// 与 [`assemble_core`] 相同，但允许宿主在注册表定型（`Arc` 化）前追加/覆盖工具。
///
/// `customize` 在内置工具、web_search、MCP 工具注册完毕、多 agent 工具注册之前调用，
/// 因此宿主追加的工具同样对子 agent 可见。设计给 Android APK 宿主注册进程内 gbrain
/// 工具用；CLI 与桌面版经 [`assemble_core`] 传空闭包，行为与拆分前逐项一致。
pub async fn assemble_core_with(
    cfg: &Config,
    layout: &Layout,
    channel_info: &RuntimeChannelInfo,
    daemon: bool,
    slash_config_path: PathBuf,
    customize: impl FnOnce(&mut ToolRegistry),
) -> Result<CoreComponents> {
    // 媒体沙箱目录：外部 channel 共用（绝对路径，供 shell 子进程经环境变量读取）。
    let media_dir = if layout.base.is_absolute() {
        layout.base.join("media")
    } else {
        std::env::current_dir()?.join(&layout.base).join("media")
    };
    let media_dir_str = media_dir.to_string_lossy().replace('\\', "/");
    // 同根不变量（dsh R2 约束 5）：宿主上报的媒体目录与本处从 layout 派生的路径
    // 必须一致——三宿主（CLI/桌面/APK）当前都从 layout.base/media 构造，漂移即宿主
    // 装配 bug。debug_assert 之外还提供 [`media_dir_consistent`] 供单测直接覆盖。
    debug_assert!(
        media_dir_consistent(channel_info.media_dir.as_deref(), &media_dir_str),
        "channel_info.media_dir({:?}) 与 bootstrap 派生 media_dir({media_dir_str}) 不一致",
        channel_info.media_dir,
    );
    // 子进程契约：技能脚本（publish_media.py / md2html.py 等）经 os.environ 读取。
    std::env::set_var("RCLAW_MEDIA_DIR", &media_dir_str);
    // 子进程契约：对声明了媒体能力的 channel 导出 RCLAW_<NAME>_ENABLED=1，
    // publish_media.py 据此决定能否为该 channel 发 MEDIA_MARKER。桌面/desktop
    // 渠道此前无人导出（cli main.rs 只显式处理 weixin/napcat，与其幂等重复），
    // 导致会话里 agent 发布媒体一直拿不到回执。
    for caps in &channel_info.channels {
        let flag = format!(
            "RCLAW_{}_ENABLED",
            caps.name.to_ascii_uppercase().replace('-', "_")
        );
        if caps.media {
            std::env::set_var(&flag, "1");
        } else {
            std::env::remove_var(&flag);
        }
    }

    // 多端同步的私有目录 `<rclaw.toml 所在目录>/sync/`（空间密钥、存储凭据、同步状态）是
    // 文件工具的禁区（docs/multi-device-sync.md §11.4）。不管同步开没开都登记：不能让模型
    // 抢在开启之前往里面放东西。
    let data_root = crate::sync::data_root_of(&slash_config_path);
    rclaw_tools::access::protect_dir(&data_root.join("sync"));

    // [skills] 技能执行参数：stdout/stderr 单流字节限额（进程级槽位，技能入口
    // 工具执行时读取；缺省 64 KiB 与历史一致——桌面/Termux 不写该键零行为变化）。
    match cfg.skills.max_output_bytes {
        Some(bytes) => rclaw_tools::set_skill_output_limit(bytes),
        None => rclaw_tools::clear_skill_output_limit(),
    }

    // [agent] soul_enabled：SOUL 人格是否注入 system prompt（进程级开关，三宿主同源）。
    rclaw_runtime::context::set_soul_enabled(cfg.agent.soul_enabled);
    if !cfg.agent.soul_enabled {
        tracing::info!("SOUL 已禁用（[agent] soul_enabled = false）：人格文件保留但不注入系统提示");
    }

    // Provider（DeepSeek / 智谱等 OpenAI 兼容）。SwappableProvider 支持 /llmodel 热切换。
    let pcfg = cfg.build_provider_config()?;
    let hot = Arc::new(SwappableProvider::new(pcfg)?);
    let provider: Arc<dyn Provider> = hot.clone();

    // 评审专用辅助 provider（[llm] review_provider）：自进化评审用便宜模型跑。
    // 与主 provider 同名时视为未配置；构造失败直接启动报错（配置 typo 早暴露）。
    let review_provider: Option<Arc<dyn Provider>> = match cfg.llm.review_provider.as_deref() {
        None | Some("") => None,
        Some(name) if name == cfg.llm.provider => None,
        Some(name) => {
            let pcfg = cfg.build_provider_config_for(name)?;
            Some(Arc::new(SwappableProvider::new(pcfg)?))
        }
    };

    // 存储句柄：会话状态库 agent/state.sqlite（打开失败 = 启动失败，不能带着无法落盘的
    // 会话跑）。MEMORY.md / USER.md 的字符上限由配置决定。
    let session = SessionStore::open(layout.clone())?;
    let memory = MemoryStore::new(layout.clone())
        .with_char_limits(cfg.agent.memory_char_limit, cfg.agent.user_char_limit);

    // cron 控制器 + 工具注册表（共享同一份 cron 任务表）。
    let cron = Arc::new(CronController::load(layout.clone())?);
    let mut tools = ToolRegistry::with_defaults(layout.base.clone(), cron.clone());
    let agent_tools_registry = Arc::new(OnceLock::new());

    // memory 工具：模型在 turn 中主动维护 MEMORY.md / USER.md（与后台自动 review 互补）。
    tools.register(Box::new(MemoryTool::new(memory.clone())));

    // skill_manage 工具：把「自进化」从建议落地为真实技能改动。
    tools.register(Box::new(SkillManageTool::new(layout.skills_dir.clone())));
    // skills_list 工具：只读技能清单（模型发现 + 桌面版技能面板共用）。
    tools.register(Box::new(SkillListTool::new(layout.skills_dir.clone())));

    // session_search 工具：跨会话历史检索（B1——agent 能召回自己的过往经历）。
    tools.register(Box::new(SessionSearchTool::new(session.clone())));
    // session_handoff 工具：跨会话上下文交接（ZCode 移植 · Layer 5，ReadSessionContext
    // 同源）——按 query 相关性把另一段会话压缩成有界交接素材。
    tools.register(Box::new(
        rclaw_runtime::session_handoff::SessionHandoffTool::new(session.clone()),
    ));
    // wxbot_* 工具：读 wxbot 通道落库的微信消息（私聊/群聊全量入库，只读）。库由
    // 通道启动时创建——通道未启用/未收到消息时工具返回友好提示，不影响装配。
    let wxbot_db_path = media_dir.join("wxbot").join("message_index.db");
    tools.register(Box::new(WxbotChatListTool::new(wxbot_db_path.clone())));
    tools.register(Box::new(WxbotChatHistoryTool::new(wxbot_db_path.clone())));
    tools.register(Box::new(WxbotMessageSearchTool::new(wxbot_db_path)));

    // 浏览器能力统一为 CDP browser_* 工具面，由宿主装配钩子注册（桌面/APK 的
    // customize 调 rclaw_tools::cdp_browser::register）；CLI/Termux 无浏览器工具。
    // web_search 工具：router 统一负责顺序、启禁、fallback、总时间预算和熔断。
    let web_search_control = if let Some(web_cfg) = cfg.web_search_runtime_config()? {
        let control = Arc::new(
            WebSearchControl::new(
                web_cfg.order,
                &web_cfg.enabled,
                web_cfg.fallback,
                web_cfg.circuit_failure_threshold,
                std::time::Duration::from_secs(web_cfg.circuit_cooldown_secs),
            )
            .map_err(anyhow::Error::msg)?,
        );
        let mut search_backends: Vec<Arc<dyn SearchBackend>> = Vec::new();
        let mut reader_backends: Vec<Arc<dyn ReaderBackend>> = Vec::new();
        let standalone_max_results = web_cfg.tool.max_results;

        if let Some(provider_cfg) = web_cfg.doubao_custom {
            let backend = Arc::new(DoubaoBackend::new(provider_cfg).map_err(anyhow::Error::msg)?);
            tools.register(Box::new(
                ProviderSearchTool::new(backend.clone(), control.clone(), standalone_max_results)
                    .map_err(anyhow::Error::msg)?,
            ));
            search_backends.push(backend);
        }
        if let Some(provider_cfg) = web_cfg.tavily {
            let client = Arc::new(TavilyClient::new(provider_cfg).map_err(anyhow::Error::msg)?);
            tools.register(Box::new(
                ProviderSearchTool::new(client.clone(), control.clone(), standalone_max_results)
                    .map_err(anyhow::Error::msg)?,
            ));
            search_backends.push(client.clone());
            reader_backends.push(client.clone());
            tools.register(Box::new(
                TavilyExtract::from_client(client, control.clone()).map_err(anyhow::Error::msg)?,
            ));
        }
        if let Some(provider_cfg) = web_cfg.deepseek {
            let backend = Arc::new(DeepSeekBackend::new(provider_cfg).map_err(anyhow::Error::msg)?);
            tools.register(Box::new(
                ProviderSearchTool::new(backend.clone(), control.clone(), standalone_max_results)
                    .map_err(anyhow::Error::msg)?,
            ));
            search_backends.push(backend.clone());
            reader_backends.push(backend);
        }
        if let Some(provider_cfg) = web_cfg.zhipu {
            let backend = Arc::new(ZhipuBackend::new(provider_cfg).map_err(anyhow::Error::msg)?);
            tools.register(Box::new(
                ProviderSearchTool::new(backend.clone(), control.clone(), standalone_max_results)
                    .map_err(anyhow::Error::msg)?,
            ));
            search_backends.push(backend.clone());
            reader_backends.push(backend);
        }
        if let Some(provider_cfg) = web_cfg.doubao_global {
            let backend = Arc::new(DoubaoBackend::new(provider_cfg).map_err(anyhow::Error::msg)?);
            tools.register(Box::new(
                ProviderSearchTool::new(backend.clone(), control.clone(), standalone_max_results)
                    .map_err(anyhow::Error::msg)?,
            ));
            search_backends.push(backend);
        }

        let tool = WebSearch::new(
            web_cfg.tool,
            control.clone(),
            search_backends,
            reader_backends,
        )
        .map_err(anyhow::Error::msg)?;
        tools.register(Box::new(tool));
        Some(control)
    } else {
        None
    };

    // MCP：解析 `[mcp]` 段，自动启动服务器并注册远端工具（限定名 `<server>__<tool>`）。
    let mcp_resolved = rclaw_tools::mcp::config::McpResolved::build(cfg.mcp.clone())
        .map_err(|e| anyhow::anyhow!("MCP 配置错误: {e}"))?;
    let _mcp_manager = if !mcp_resolved.servers.is_empty() {
        let manager = Arc::new(rclaw_tools::mcp::McpManager::load(mcp_resolved).await?);
        let before = tools.schemas().len();
        manager.extend_registry(&mut tools).await?;
        let added = tools.schemas().len() - before;
        tracing::info!("已注册 {added} 个 MCP 工具");
        Some(manager)
    } else {
        None
    };

    // 宿主定制点（APK：进程内 gbrain 工具等）；默认空操作。
    customize(&mut tools);

    // 精简 opts：与原 main.rs 一致，传给 AgentToolRuntime（见函数注释）——
    // stream/daemon 之外带上子代理也会读的行为开关：verify_candidate_patches（交叉验证
    // 在 run_task_inner 里跑）与工具结果落盘阈值（子代理工具循环同样走 spill）；不随
    // 配置传入就永远停在默认值。子代理专属选项（唤醒 / 自动转后台 / 升级等待等）
    // 当前无配置项，取默认值。
    // LLM 重试总预算按 provider 单次超时派生（两边同一个值）：预算写死 600s 时，用户把
    // `[llm] request_timeout_secs` 调到 600s 以上，每次合法长调用都会被预算截断。
    let llm_retry_budget = rclaw_runtime::options::derive_llm_retry_budget(
        std::time::Duration::from_secs(cfg.llm.request_timeout_secs),
    );
    let runtime_opts = AgentOptions {
        stream_enabled: cfg.llm.stream,
        llm_retry_budget,
        daemon,
        verify_candidate_patches: cfg.agent.verify_candidate_patches,
        tool_result_artifact_enabled: cfg.agent.tool_result_artifact_enabled,
        tool_result_artifact_bytes: cfg.agent.tool_result_artifact_bytes,
        workflow_background: cfg.agent.workflow_background,
        workflow_legacy_tool: cfg.agent.workflow_legacy_tool,
        max_active_workflow_runs: cfg.agent.max_active_workflow_runs.max(1),
        workflow_command_confirm: cfg.agent.workflow_command_confirm,
        workflow_activation: cfg.agent.workflow_activation,
        ..AgentOptions::default()
    };

    // 按 [[llm.providers]] 名字构建独立 provider 的解析器：Bot Mode 的 BotRegistry
    // 与子代理 `model` 入参（Layer 2b）共用同一套语义，只建一份。
    let provider_factory: rclaw_runtime::agent_tools::ModelFactory = {
        let cfg = cfg.clone();
        Arc::new(move |name: &str| -> Option<Arc<dyn rclaw_llm::Provider>> {
            cfg.build_provider_config_for(name)
                .ok()
                .and_then(|pcfg| rclaw_llm::SwappableProvider::new(pcfg).ok())
                .map(|p| Arc::new(p) as Arc<dyn rclaw_llm::Provider>)
        })
    };

    // 多 agent 工具：子 agent 共享同一套普通工具；OnceLock 延迟回填避免自引用构造。
    let agent_runtime = AgentToolRuntime::new(
        provider.clone(),
        memory.clone(),
        layout.clone(),
        session.journal(),
        runtime_opts,
        agent_tools_registry.clone(),
        channel_info.clone(),
        web_search_control.clone(),
    );
    // Layer 2b（ZCode 移植）：子代理独立模型/推理级别——Agent 工具的 `model` 入参按
    // [[llm.providers]] 名字解析为独立 provider（入参校验期已拒绝未知名字）。
    // 必须在任何 clone 交给工具之前注入（factory 槽位对全部 clone 共享，这里只是
    // 让装配顺序一眼可见）。
    agent_runtime.set_model_factory(provider_factory.clone());
    tools.register(Box::new(TeamCreateTool::new(agent_runtime.clone())));
    tools.register(Box::new(TeamDeleteTool::new(agent_runtime.clone())));
    tools.register(Box::new(TaskCreateTool::new(agent_runtime.clone())));
    tools.register(Box::new(TaskUpdateTool::new(agent_runtime.clone())));
    tools.register(Box::new(TaskListTool::new(agent_runtime.clone())));
    tools.register(Box::new(TaskGetTool::new(agent_runtime.clone())));
    tools.register(Box::new(AgentStatusTool::new(agent_runtime.clone())));
    tools.register(Box::new(AgentWaitTool::new(agent_runtime.clone())));
    tools.register(Box::new(AgentCancelTool::new(agent_runtime.clone())));
    tools.register(Box::new(AgentResumeTool::new(agent_runtime.clone())));
    tools.register(Box::new(SendMessageTool::new(agent_runtime.clone())));
    // 确定性计划工作流：主循环专用（子代理被 is_subagent_blocked_tool 拒绝，计划不可嵌套）。
    tools.register(Box::new(PlanRunTool::new(agent_runtime.clone())));
    // Layer 3（ZCode 移植）：escalate 提问通道——计划步骤内提问（子代理面），
    // ResolveWorkflowQuestion 应答（主代理面；对子代理屏蔽）。
    tools.register(Box::new(rclaw_runtime::agent_tools::EscalateTool::new(
        agent_runtime.clone(),
    )));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::ResolveWorkflowQuestionTool::new(agent_runtime.clone()),
    ));
    // Layer 5（ZCode 移植）：write/edit/delete 文件 checkpoint + 按 messageId 选点回滚
    //（checkpoint 与会话消息同库，按当前会话键隔离）。
    tools.register(Box::new(rclaw_runtime::turn::rewind::RewindFilesTool::new(
        session.clone(),
    )));
    // Layer 3 引擎：动态工作流工具面（主代理专属，子代理被屏蔽表拒绝）。
    // 技能文件首次安装 / 旧契约版本刷新 + 完整读取观察者（技能门 hash 登记）。
    if let Err(error) = rclaw_runtime::agent_tools::ensure_skill_file(&layout.base) {
        tracing::warn!(
            "安装 dynamic-workflows 技能文件失败（文件缺失时技能门无法通过；旧版文件仍在时模型会继续读到旧契约）: {error}"
        );
    }
    rclaw_runtime::agent_tools::install_workflow_skill_observer(
        session.journal(),
        layout.base.clone(),
    );
    let workflow_service = rclaw_runtime::agent_tools::WorkflowService::new(
        agent_runtime.clone(),
        layout,
        rclaw_runtime::agent_tools::WorkflowOptions {
            background: cfg.agent.workflow_background,
            legacy_tool: cfg.agent.workflow_legacy_tool,
            max_active: cfg.agent.max_active_workflow_runs.max(1),
            command_confirm: cfg.agent.workflow_command_confirm,
            activation: cfg.agent.workflow_activation,
        },
    );
    tools.register(Box::new(
        rclaw_runtime::agent_tools::CreateWorkflowTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::AmendWorkflowTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::ResumeWorkflowRunTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::ListWorkflowRunsTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::GetWorkflowRunTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::CancelWorkflowRunTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(rclaw_runtime::agent_tools::SaveWorkflowTool::new(
        workflow_service.clone(),
    )));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::ListSavedWorkflowsTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::EvalWorkflowSnippetTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::FillWorkflowHoleTool::new(workflow_service.clone()),
    ));
    if cfg.agent.workflow_legacy_tool {
        tools.register(Box::new(rclaw_runtime::agent_tools::WorkflowRunTool::new(
            workflow_service.clone(),
        )));
    }
    // Bot Mode（ADR-0006）：bot 注册表 + message_agent 交接工具。registry 在
    // web_search_control 之后构建（bot 提示需要搜索工具面状态）；此时 Agent/Task
    // 等多 agent 工具还没注册，装配完成后由 set_tool_schemas 回填终态注册快照并
    // 重建 persona；router 由二进制建 inbound 总线后经 bot_router_slot 回填。
    let bots = Arc::new(BotRegistry::new(
        layout,
        provider_factory,
        web_search_control.as_deref(),
        cfg.agent.memory_char_limit,
        cfg.agent.user_char_limit,
    ));
    let bot_router_slot: Arc<OnceLock<Arc<rclaw_runtime::BotRouter>>> = Arc::new(OnceLock::new());
    tools.register(Box::new(MessageAgentTool::new(
        bots.clone(),
        bot_router_slot.clone(),
    )));
    // 保留一个句柄给调用方（AgentToolRuntime 是 Clone 的 Arc 聚合）。
    let agent_runtime_handle = agent_runtime.clone();
    tools.register(Box::new(ClaudeAgentTool::new(
        agent_runtime.clone(),
        "Agent",
    )));
    tools.register(Box::new(ClaudeAgentTool::new(agent_runtime, "Task")));

    // 全部工具注册完毕：回填终态注册快照并重建 bot persona（按注册差异裁剪的
    // 提示文案从此与实际工具面一致）。
    bots.set_tool_schemas(tools.schemas().to_vec());
    bots.reload(web_search_control.as_deref());

    let tools = Arc::new(tools);
    let _ = agent_tools_registry.set(tools.clone());

    // 压缩 token 预算派生：context_length / threshold / tail 未显式配置时按模型窗口派生。
    let (derived_threshold, derived_tail) =
        rclaw_runtime::options::derive_compression_token_budgets(
            cfg.selected_context_length(),
            cfg.selected_effective_max_tokens(),
        );
    // 运行期实际采用的阈值/尾窗（显式配置优先）——注册表与 AgentOptions 必须
    // 用同一份值做会话模型窗口校验，不能拿派生值代替。
    let effective_threshold = if cfg.agent.compression_threshold_tokens != 0 {
        cfg.agent.compression_threshold_tokens
    } else {
        derived_threshold
    };
    let effective_tail = if cfg.agent.compression_tail_token_budget != 0 {
        cfg.agent.compression_tail_token_budget
    } else {
        derived_tail
    };

    // 斜杠命令注册表：搜索控制与模型/思考切换持久化到调用方指定的 rclaw.toml 路径。
    // 后面收尾没存完的同步设置还要写回同一个文件：留一份路径。
    let sync_config_path = slash_config_path.clone();
    let slash = Arc::new({
        let reg = SlashRegistry::new(
            hot.clone(),
            slash_config_path,
            cfg.effective_provider_name().to_string(),
        )
        .with_session_store(session.clone())
        .with_session_budget(effective_threshold, effective_tail)
        // 跨 provider 切换用：解析调用方传入的**事务快照文本**（与写回同一份），
        // 不做遗留节物理写回，选中目标条目并用它自己的 key 构造；构造失败时
        // 调用方明确报错且不改运行时。
        .with_provider_factory(Arc::new(
            move |name: &str,
                  text: &str,
                  over: Option<&rclaw_runtime::slash::ProviderProfileOverride<'_>>| {
                // 解析调用方传入的事务快照，不再独立读盘：校验、编辑、构造 live 用同一份文本。
                let latest = Config::from_toml(text)
                    .map_err(|error| rclaw_llm::redact_secrets(&format!("{error:#}")))?;
                let built = match over {
                    Some(over) => latest.build_provider_config_for_profile(
                        name,
                        &crate::config::ProviderProfileParams {
                            model: over.model,
                            media_wire: over.media_wire,
                            thinking: over.thinking,
                            reasoning_effort: over.reasoning_effort,
                            reasoning_field: over.reasoning_field,
                            max_tokens_key: over.max_tokens_key,
                            max_tokens: over.max_tokens,
                        },
                    ),
                    None => latest.build_provider_config_for(name),
                };
                built.map_err(|error| rclaw_llm::redact_secrets(&format!("{error:#}")))
            },
        ));
        match web_search_control.clone() {
            Some(control) => reg.with_web_search_control(control),
            None => reg,
        }
    });

    let derived_summary_ceiling = rclaw_runtime::options::derive_summary_token_ceiling(
        cfg.selected_context_length(),
        cfg.agent.compression_summary_max_tokens as usize,
    );
    let opts = AgentOptions {
        stream_enabled: cfg.llm.stream,
        llm_retry_budget,
        max_concurrent_turns: cfg.agent.max_concurrent_turns,
        context_length: cfg.selected_context_length(),
        session_compression_enabled: cfg.agent.session_compression,
        compression_protect_first: cfg.agent.compression_protect_first,
        compression_keep_recent: cfg.agent.compression_keep_recent,
        compression_threshold_tokens: effective_threshold,
        compression_tail_token_budget: effective_tail,
        compression_tail_min_floor: cfg.agent.compression_tail_min_floor,
        compression_summary_max_tokens: cfg.agent.compression_summary_max_tokens,
        compression_summary_context_ceiling: derived_summary_ceiling,
        auto_memory_enabled: cfg.agent.auto_memory,
        auto_evolve_enabled: cfg.agent.auto_evolve,
        auto_review_tooled: cfg
            .agent
            .auto_review_tooled
            .unwrap_or(cfg.agent.auto_evolve),
        auto_review_max_iters: cfg.agent.auto_review_max_iters,
        auto_review_max_input_tokens: cfg.agent.auto_review_max_input_tokens,
        memory_review_nudge_interval: cfg.agent.memory_review_nudge_interval,
        skill_review_nudge_interval: cfg.agent.skill_review_nudge_interval,
        skill_curator_enabled: cfg.agent.skill_curator,
        skill_curator_interval_hours: cfg.agent.skill_curator_interval_hours,
        skill_stale_after_days: cfg.agent.skill_stale_after_days,
        skill_archive_after_days: cfg.agent.skill_archive_after_days,
        verify_candidate_patches: cfg.agent.verify_candidate_patches,
        goal_audit_enabled: cfg.agent.goal_audit_enabled,
        tool_result_artifact_enabled: cfg.agent.tool_result_artifact_enabled,
        tool_result_artifact_bytes: cfg.agent.tool_result_artifact_bytes,
        // 工作流启用方式两份 opts 都写：工具描述读 runtime_opts，主循环侧日后若按模式
        // 调整提示 / 用法文案时读这份，避免只在一边生效。
        workflow_activation: cfg.agent.workflow_activation,
        daemon,
        ..AgentOptions::default()
    };

    // 多端同步：这里只备料（不起线程、不碰磁盘），引擎要等宿主建出 AgentLoop 才能接上
    // ——它靠运行时的会话生命周期句柄与 turn 互斥。
    // 上次保存存储设置只写了一半（TOML 还没换上）：按落盘的更新意图把 `[sync]` 补齐，
    // 再交给引擎；secrets 由引擎按同一条意图收尾。两个文件最终收敛到同一套。
    // 补写必须和保存走同一把协议锁，并在锁内重读意图与磁盘上的配置：另一个进程可能
    // 刚好在这期间提交了另一套存储设置（TOML、凭据、连接都换了，意图也清了），拿锁外
    // 读到的旧意图或旧 TOML 写盘，会把已经生效的新设置回退。拿不到锁就整次让行。
    let mut sync_config = cfg.sync.clone();
    let sync_paths = rclaw_sync::SyncPaths::new(&data_root);
    match rclaw_sync::StorageLock::try_acquire(&sync_paths) {
        Ok(Some(_lock)) => {
            let on_disk = match std::fs::read_to_string(&sync_config_path) {
                Ok(text) => match Config::parse_str(&text) {
                    Ok(config) => Some(config.sync),
                    Err(error) => {
                        tracing::warn!(
                            "重读 {} 失败，本次启动不补写存储设置: {error}",
                            sync_config_path.display()
                        );
                        None
                    }
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // 还没有 rclaw.toml：以这次启动读到的配置为基准。
                    Some(sync_config.clone())
                }
                Err(error) => {
                    tracing::warn!(
                        "读 {} 失败，本次启动不补写存储设置: {error}",
                        sync_config_path.display()
                    );
                    None
                }
            };
            if let Some(base) = on_disk {
                match rclaw_sync::storage_intent_plan(&sync_paths, &base) {
                    Ok(Some(intent)) => {
                        // 意图只补存储设置（以及向导里明确编辑过的设备名）：这期间别处
                        // 改过的范围/通道不能被一份旧意图回退。
                        let mut merged = base.clone();
                        merged.apply_storage_from(&intent.config);
                        if let Some(edit) = &intent.device_name_edit {
                            // 只在名字仍是这次编辑的起点/终点时采用：之后别处已经改到
                            // 第三个名字的话，这次编辑过期了。
                            if merged.device_name == edit.from || merged.device_name == edit.to {
                                merged.device_name = edit.to.clone();
                            }
                        }
                        if merged != base {
                            match crate::sync::save_sync_config(&sync_config_path, &base, &merged) {
                                Ok(()) => sync_config = merged,
                                Err(error) => {
                                    // 没写成就按磁盘上这一份启动：意图留着，worker 的
                                    // `same_storage` 会因目标与配置不一致而保留它，下次
                                    // 启动再补。不能拿命令里的目标（还没落盘）去连存储。
                                    tracing::warn!(
                                        "补齐没存完的存储设置失败（下次启动再试）: {error}"
                                    );
                                    sync_config = base;
                                }
                            }
                        } else {
                            sync_config = base;
                        }
                    }
                    Ok(None) => sync_config = base,
                    Err(error) => tracing::warn!("读取没存完的存储设置失败: {error}"),
                }
            }
        }
        Ok(None) => {
            tracing::info!("另一个进程正在保存同步存储设置，启动补写让行（下次启动再试）")
        }
        Err(error) => {
            tracing::warn!("拿同步存储设置的协议锁失败，本次启动不补写: {error}")
        }
    }
    // 引擎在打开连接/待机接手前会调它，按磁盘确认同步设置（配置解析与宿主启动时
    // 完全同一条路：Windows 路径字面量归一化、退役节剥离都在 `Config::parse_str` 里）。
    let refresh_config: Option<rclaw_sync::ConfigRefresh> = Some(Arc::new({
        let path = sync_config_path;
        move || match std::fs::read_to_string(&path) {
            Ok(text) => match Config::parse_str(&text) {
                Ok(config) => Ok(Some(config.sync)),
                Err(error) => {
                    tracing::warn!(
                        "重读 {} 确认同步设置失败（稍后再试）: {error}",
                        path.display()
                    );
                    Err(())
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => {
                tracing::warn!(
                    "读 {} 确认同步设置失败（稍后再试）: {error}",
                    path.display()
                );
                Err(())
            }
        }
    }));
    let sync = crate::sync::SyncSeed::new(
        sync_config,
        data_root,
        session.clone(),
        memory.clone(),
        cron.clone(),
        bots.clone(),
        web_search_control.clone(),
        refresh_config,
    );

    Ok(CoreComponents {
        hot,
        provider,
        session,
        memory,
        layout: layout.clone(),
        tools,
        opts,
        cron,
        slash,
        agent_runtime: agent_runtime_handle,
        bots,
        bot_router_slot,
        review_provider,
        web_search_control,
        _mcp_manager,
        sync,
    })
}

#[cfg(test)]
mod tests {
    use super::media_dir_consistent;

    #[test]
    fn media_dir_consistency_invariant() {
        // 同根：宿主上报 == bootstrap 派生（三宿主的现行构造）。
        assert!(media_dir_consistent(
            Some("/data/app/files/agent/media"),
            "/data/app/files/agent/media"
        ));
        // None = 宿主未上报（未启用媒体），放行。
        assert!(media_dir_consistent(None, "/x/media"));
        // 不一致 = 宿主装配漂移，debug_assert 会炸。
        assert!(!media_dir_consistent(Some("/other/media"), "/x/media"));
    }
}
