//! 会话页「模型 + 思考强度 + 联网搜索」选择器的能力判定与状态。
//!
//! 付费模型按 **live provider 的能力族 + 精确模型名** 判定；免费网页模型的档位
//! 直接来自动态目录（§22.1）。`ModelOption` 是两条路径的统一展示形态：
//! - `tier` 区分付费/免费（UI 分组）；
//! - `login_state` 给出登录侧门（needs_login 拦发送，§15.7）；
//! - `supports_search` 控制联网搜索开关（§24.3）。

use serde::Serialize;

use rclaw_llm::{ProviderConfig, ProviderFlavor, SwappableProvider};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThinkingOption {
    pub value: String,
    pub label: String,
}

/// 已知档位的展示名（目录里出现未知值时不翻译，直接显示原值）。
/// 各档位必须可区分（2026-12-05 真机缺陷：MiniMax 目录同时发布 low 与
/// medium，都映射「低」让思考强度出现两个「低」；同理 xhigh/max 拆开——
/// MiniMax effort_options 两者都有，xhigh < max）。
pub fn thinking_option(value: &str) -> ThinkingOption {
    let label = match value {
        "disabled" | "off" | "none" => "关闭",
        "low" => "低",
        "medium" => "中",
        "high" => "高",
        "xhigh" => "极高",
        "max" => "最高",
        other => other,
    };
    ThinkingOption {
        value: value.to_string(),
        label: label.to_string(),
    }
}

/// 当前模型的思考强度状态（供 Tauri 命令 / UI 渲染）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThinkingState {
    pub supported: bool,
    pub provider: String,
    pub model: String,
    /// 当前档位；None = 未显式配置（服务端默认）。
    pub current: Option<String>,
    pub options: Vec<ThinkingOption>,
}

/// 联网搜索开关状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct SearchState {
    pub supported: bool,
    pub current: bool,
}

/// 模型选择器里的一个模型（含该模型可用的思考档位与搜索能力）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelOption {
    pub model: String,
    pub label: String,
    pub provider: String,
    /// `paid` | `free`
    pub tier: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    pub media: bool,
    pub efforts: Vec<ThinkingOption>,
    pub supports_search: bool,
    /// 模型列表是否为内置 fallback/已过期（免费模型；UI 标注「模型列表未刷新」）。
    #[serde(default)]
    pub catalog_stale: bool,
    /// 目录默认档（免费模型）：None = 未选档即服务端默认——UI 据此决定是否
    /// 提供「默认（跟随厂商）」清除项（有具体默认档的模型点默认＝选该档，
    /// 无需单独入口；r2 评审 P2-1）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_thinking: Option<String>,
    /// 免费模型：厂商是否有 refresh 接口（到期先续期，失败才重登）。
    #[serde(default)]
    pub refreshable: bool,
    /// 免费模型：本地是否有凭据（决定「发送前是否必须打开登录窗」）。
    #[serde(default)]
    pub credential_present: bool,
    /// 免费模型（清言）：本地凭据是否为**可用的 app 手机号账号**（方案 B）。
    /// UI 据此标注「更换账号 / 退出账号」；旧 web 凭据与已失效且无 refresh
    /// 的手机凭据在聊天侧按游客处理，不算已登录账号。
    #[serde(default)]
    pub app_account: bool,
    /// `ready` | `needs_login` | `unavailable`
    pub login_state: String,
    pub badge: String,
    pub color: String,
}

/// 模型选择器状态：当前 provider/model 与候选模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelState {
    pub supported: bool,
    pub provider: String,
    pub model: String,
    pub models: Vec<ModelOption>,
    /// 当前选择不可发送的结构化原因：disabled/model_removed/needs_login/invalid_selection。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

/// 一次下发「模型 + 思考强度 + 搜索」的完整状态（切换后前端一次更新）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LlmState {
    /// 单调递增版本：GET / SET 回执 / 广播都按它排序，前端只应用更新的版本。
    pub revision: u64,
    pub model: ModelState,
    pub thinking: ThinkingState,
    #[serde(default)]
    pub search: SearchState,
}

impl ThinkingState {
    /// agent 未启动 / 当前模型不支持时的空状态。
    pub fn unsupported(provider: String, model: String) -> Self {
        Self {
            supported: false,
            provider,
            model,
            current: None,
            options: Vec::new(),
        }
    }
}

fn is_deepseek_family(model: &str) -> bool {
    matches!(
        model,
        "deepseek-flash" | "deepseek-v4-flash" | "deepseek-v4-flash-vision-exp" | "deepseek-v4-pro"
    )
}

fn is_supported_glm(model: &str) -> bool {
    matches!(model, "glm-5.3-flash" | "glm-5.4")
}

/// 按 live 配置给出可选档位。
pub fn options_for(config: &ProviderConfig) -> Vec<ThinkingOption> {
    let model = config.default_model.trim().to_ascii_lowercase();
    let values: &[&str] = match config.flavor {
        ProviderFlavor::DeepSeek if is_deepseek_family(&model) => {
            &["disabled", "low", "high", "max"]
        }
        ProviderFlavor::Zhipu if is_supported_glm(&model) => &["low", "high", "max"],
        _ => &[],
    };
    values.iter().map(|value| thinking_option(value)).collect()
}

/// 按"将要切换到的模型"给出可选档位（模型选择器里展示每个候选模型的档位）。
pub fn options_for_model(model: &str) -> Vec<ThinkingOption> {
    let model = model.trim().to_ascii_lowercase();
    let values: &[&str] = if is_deepseek_family(&model) {
        &["disabled", "low", "high", "max"]
    } else if is_supported_glm(&model) {
        &["low", "high", "max"]
    } else {
        &[]
    };
    values.iter().map(|value| thinking_option(value)).collect()
}

/// 当前档位：关闭（或 effort=none）必须映射到当前模型实际可选的档位；
/// 否则 UI 会显示「默认」而丢失真实状态。
pub fn current_for(config: &ProviderConfig) -> Option<String> {
    let options = options_for(config);
    let has = |value: &str| options.iter().any(|option| option.value == value);
    if config.reasoning.thinking == Some(false)
        || config.reasoning.effort.as_deref() == Some("none")
    {
        if has("disabled") {
            Some("disabled".to_string())
        } else if has("low") {
            // glm-5.4 的 disabled 实际落到 low；UI 不暴露「关闭」但必须显示有效档位。
            Some("low".to_string())
        } else {
            None
        }
    } else {
        config
            .reasoning
            .effort
            .clone()
            .filter(|effort| !effort.is_empty())
    }
}

/// 从一份 live 配置生成思考强度状态（模型/选项/当前档位必须来自同一快照）。
pub fn state_from_config(config: &ProviderConfig) -> ThinkingState {
    let options = options_for(config);
    ThinkingState {
        supported: !options.is_empty(),
        provider: config.name.clone(),
        model: config.default_model.clone(),
        current: current_for(config),
        options,
    }
}

/// 从 live provider 读取状态；读取失败时返回 unsupported（UI 隐藏，不报错）。
pub fn state_from(provider: &SwappableProvider) -> ThinkingState {
    match provider.current_config() {
        Ok(config) => state_from_config(&config),
        Err(_) => ThinkingState::unsupported(String::new(), String::new()),
    }
}

/// 切换档位后的 reasoning 配置。
///
/// - `disabled`/`off`：关闭思考，同时清空 effort（避免服务端仍按旧档位思考）；
/// - 其它：开启思考 + 对应 effort。
pub fn reasoning_for(value: &str) -> Option<rclaw_llm::ReasoningConfig> {
    match value {
        "disabled" | "off" | "none" => Some(rclaw_llm::ReasoningConfig {
            thinking: Some(false),
            effort: None,
        }),
        "low" | "medium" | "high" | "max" | "xhigh" => Some(rclaw_llm::ReasoningConfig {
            thinking: Some(true),
            effort: Some(value.to_string()),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn known_level_labels_are_distinct() {
        // 2026-12-05 真机缺陷：low/medium 同映射「低」，MiniMax 目录
        // (off/low/medium/high/max) 渲染出两个「低」。回归：常见档位集合的
        // 展示名两两可区分（含 xhigh/max 同现的 MiniMax effort_options）。
        for values in [
            &["off", "low", "medium", "high", "max"][..],
            &["disabled", "low", "high", "max"][..],
            &["low", "medium", "high", "xhigh", "max"][..],
        ] {
            let mut labels = BTreeSet::new();
            for value in values {
                assert!(labels.insert(thinking_option(value).label), "{value}");
            }
        }
        assert_eq!(thinking_option("medium").label, "中");
        assert_eq!(thinking_option("xhigh").label, "极高");
        // 未知值不翻译，直接显示原值。
        assert_eq!(thinking_option("mystery").label, "mystery");
    }
}
