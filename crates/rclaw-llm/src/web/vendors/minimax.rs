//! MiniMax Agent 国内站与国际站适配器。
//!
//! 协议依据：`work_tmp/webproto/minimax.md`（2026-11-30）。
//! - 每个请求都带 23 项指纹查询串 + `x-signature`（md5(ts+SALT+body)）+
//!   `yy`（md5(encodeURIComponent(path?query) + "_" + body + md5(ms) + "ooui")）；
//! - 聊天分三步：`/config` → `/agent` 取 numeric agent_id → 建 session → message；
//! - SSE 按 `type` 数值分派：6=chunk（增量）、2=整条消息（只认显式 assistant
//!   对象；正文增量缺席时在终态兜底交付——thinking-only 流的答案在这里）、
//!   10=心跳；`[DONE]` 结束。

use std::time::Duration;

use serde_json::{json, Value};

use super::util::SendWithCancel as _;
use crate::error::{LlmError, Result};
use crate::provider::{OnReasoning, OnText};

use super::super::projection::WebPrompt;
use super::super::sse::{self, Control, SseLimits};
use super::super::{
    catalog::canonical_id, minimax_credential_origin, StreamEnd, WebCredential, WebErrorKind,
    WebModel, WebProvider, WebReply, WebVendor, MINIMAX_CHINA_ORIGIN,
};
use super::util;

struct Endpoints {
    api: &'static str,
    stream: &'static str,
    region: &'static str,
}

enum RequestHost {
    Api,
    Stream,
}

fn endpoints(credential: &WebCredential) -> Result<Endpoints> {
    let api = minimax_credential_origin(credential)
        .ok_or_else(|| LlmError::Config("MiniMax 登录页来源不受支持".to_string()))?;
    let (stream, region) = if api == MINIMAX_CHINA_ORIGIN {
        ("https://agent-stream.minimax.cn", "cn")
    } else {
        ("https://agent-stream.minimax.io", "en")
    };
    Ok(Endpoints {
        api,
        stream,
        region,
    })
}

const SALT: &str = "I*7Cf%WZ#S&%1RlZJ&C2";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 发送侧接受的账号 ID 判据 = 身份接口可入库的判据（r12-P1）：非零、纯数字、
/// 可解析为 u64——与 `real_user_id_value` 的字符串臂同口径。登录能入库的 ID
/// 必须能发送；此前聊天用 6–20 位页面候选口径，会把登录成功的短 ID 拒在门外。
fn sendable_real_user_id(value: &str) -> bool {
    !value.is_empty()
        && value != "0"
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<u64>().is_ok_and(|id| id > 0)
}

/// 聊天/目录发送侧的 `real_user_id` 读取（r11-P2）：缺失或无效一律
/// `MaterialIncomplete`（重试无意义、凭据保留、引导重登），绝不把哨兵 "0"
/// 送进任何消息/目录端点。
fn chat_real_user_id(credential: &WebCredential) -> Result<&str> {
    credential
        .get("real_user_id")
        .filter(|id| sendable_real_user_id(id))
        .ok_or_else(|| LlmError::Web {
            kind: WebErrorKind::MaterialIncomplete,
            message: "MiniMax 登录材料缺少账号 ID，请重新登录".to_string(),
        })
}

pub async fn chat(
    provider: &WebProvider,
    prompt: &WebPrompt,
    on_text: OnText,
    on_reasoning: OnReasoning,
) -> Result<WebReply> {
    provider.check_active()?;
    if !prompt.media.is_empty() {
        return Err(LlmError::Web {
            kind: WebErrorKind::Unavailable,
            message: "MiniMax 首版未开放附件上传".to_string(),
        });
    }
    let credential = provider.credential();
    let token = credential.require("token", "token")?;
    // r11-P2/r12-P1：`"0"` 这个哨兵只允许身份探测路径使用（fetch_identity
    // 显式传 "0"）；聊天链的 device_id/user_id 全部来自该字段——存量「只有
    // token」的旧凭据在这里直接要求重登，绝不能把 1 位 device_id 送进消息
    // 端点（message 只接受 8 位左右纯数字，实测 401）。接受判据与身份入库
    // 同口径（见 sendable_real_user_id）。
    let real_user_id = chat_real_user_id(credential)?;

    let agent_id = discover_agent(provider, token, real_user_id).await?;
    if !is_single_path_segment(&agent_id) {
        return Err(LlmError::BadResponse(
            "MiniMax 返回的 agent_id 不是合法路径段".to_string(),
        ));
    }
    let session_id = create_session(provider, token, real_user_id, &agent_id).await?;

    // 思考档三分见 model_object（2026-12-05 真机目录实测）。
    let model = model_object(
        &provider.model().vendor_model,
        provider.model().context_length,
        &provider.model().thinking_levels,
        provider.effort(),
    );
    // 官网 body 就这四键：content（纯文本）/model/turn_id/worktreeMode；
    // 无 mode、无 attachments（文档标注 optional，实测均不发）。
    let body = json!({
        "content": prompt.plain_text(),
        "turn_id": util::uuid_v4(),
        "worktreeMode": false,
        "model": model,
    });

    // 官网 message 端点**不含 agent_id 段**（2026-12-05 抓包实锤：
    // `POST {stream}/minimax-cloud/api/v1/session/{sid}/message`）；旧实现
    // 多写的 `/agent/{agent_id}` 段在真机会得到未知响应。
    let path = format!("/minimax-cloud/api/v1/session/{session_id}/message");
    let response = signed_request(
        provider,
        token,
        real_user_id,
        reqwest::Method::POST,
        RequestHost::Stream,
        &path,
        Some(&body),
        true,
    )
    .await?;
    match response.status().as_u16() {
        401 => {
            return Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: "MiniMax 登录已失效，请重新登录".to_string(),
            });
        }
        403 => {
            // 风控/权限拒绝不能证明登录失效：保留凭据，不触发清除。
            return Err(LlmError::Web {
                kind: WebErrorKind::Forbidden,
                message: "MiniMax 拒绝该请求（403），请稍后重试".to_string(),
            });
        }
        _ => {}
    }
    let response = sse::ensure_success(response, "MiniMax").await?;

    let mut state = StreamState::default();
    sse::read_sse_with(response, SseLimits::default(), false, false, |event| {
        handle_data(&mut state, event.data.trim(), &on_text, &on_reasoning)
    })
    .await?;
    // 聚合候选解析/长度归约/交付的唯一入口（r5-P1-2）：见 finalize_on_success。
    let state = finalize_on_success(state, &on_text, &on_reasoning);

    let end = end_state(&state);
    Ok(WebReply {
        text: state.text.clone(),
        reasoning: state.reasoning.clone(),
        usage: None,
        end,
        vendor_stop: state.vendor_stop.clone(),
        error: state.error,
        vendor_code: None,
    })
}

/// 聊天 body 的 model 对象（纯函数便于测试）。官网抓包（2026-12-05，
/// agent.minimax.cn 会话内真实发送）：provider_id/model_id/reasoning/
/// thinking.effort/context_limit 五键，**无 variant**（文档 §6 的 variant 是
/// 打包分析推定，实测不发）。
///
/// 思考档三分（2026-12-05 真机目录实测）：显式关闭 → reasoning:false；
/// 有档位目录 → reasoning:true + effort 透传；无档位目录（如 M3
/// switchable 且未列 effort_options）→ **省略 reasoning**，服务端按模型
/// 默认（M3 默认开思考）。旧逻辑 levels 为空时发 reasoning:false，会把
/// M3 的思考强制关掉。
fn model_object(
    vendor_model: &str,
    context_length: usize,
    thinking_levels: &[String],
    effort: Option<&str>,
) -> Value {
    let mut model = json!({
        "provider_id": "minimax",
        "model_id": vendor_model,
        "context_limit": context_length,
    });
    if matches!(effort, Some("off") | Some("none")) {
        model["reasoning"] = json!(false);
    } else if !thinking_levels.is_empty() {
        model["reasoning"] = json!(true);
        if let Some(effort) = effort {
            model["thinking"] = json!({"effort": effort});
        }
    }
    model
}

/// 单帧归约：`[DONE]` 只是传输分隔符，业务完成必须 chunk/message 的 finish 标记。
fn handle_data(
    state: &mut StreamState,
    data: &str,
    on_text: &OnText,
    on_reasoning: &OnReasoning,
) -> Result<Control> {
    if data.is_empty() {
        return Ok(Control::Continue);
    }
    if data == "[DONE]" {
        return Ok(Control::Stop);
    }
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        state.business_error = true;
        state.error.get_or_insert(WebErrorKind::ProtocolAborted);
        return Ok(Control::Continue);
    };
    state.apply(&value, on_text, on_reasoning);
    Ok(Control::Continue)
}

fn end_state(state: &StreamState) -> StreamEnd {
    if state.business_error {
        StreamEnd::BusinessError
    } else if state.limit_exceeded {
        // 超限且无法证明安全（r5-P0-1）：本地限额，禁止成功落库。
        StreamEnd::LimitExceeded
    } else if state.stream_incomplete {
        // 歧义长度无法排除属于当前答复（r6-P0-2）：流不完整，阻止落库。
        StreamEnd::Truncated
    } else if state.done {
        StreamEnd::Completed
    } else {
        StreamEnd::TransportClosed
    }
}

/// closing type=2 assistant 聚合帧的候选（r1-P1-1/r2-P1-2）。候选只携带
/// 正文/思考与**准入时的原始**归属维度；归并仅发生在共享显式 `msg_id` 且
/// 兼容唯一的候选之间，且只合并正文/思考（r7-P0-2：不补维度，终态统一用
/// 证据补齐/淘汰）。
#[derive(Debug, Default, Clone)]
struct Aggregation {
    content: String,
    thinking: String,
    /// 准入时的原始归属（缺失维度由终态证据补齐/判歧义，r7-P0-2）。
    msg_id: Option<String>,
    turn_id: Option<String>,
    /// 准入时 turn 缺失（r8-P0-2）：终态按该标记尝试证据补齐；字段是否
    /// 实际依赖缺失 turn 由下方两个胜出标记记录（r9-P1-1）。
    originally_missing_turn: bool,
    /// 来源证据互相矛盾、归属无法唯一确认（r6-P0-1）：不参与交付。
    ambiguous: bool,
    /// 胜出正文来自缺失 turn 的候选（r9-P1-1）：限额与交付按实际补位字段
    /// 核对，未胜出的候选不再影响整次答复。
    content_from_missing_turn: bool,
    /// 胜出思考来自缺失 turn 的候选（r9-P1-1）。
    thinking_from_missing_turn: bool,
}

/// 同消息归属证据（r9-P2-2：只存 ID 维度）。通过角色与双层 ID 校验的
/// assistant 聚合帧（含随后被拒收/空白/超限丢弃的载荷）一律先记录，再走
/// 任何弃载路径（r7-P0-1/P0-3）；长度信号在证据入口即时归约或锁存待判
/// （r8-P0-1），不再经由该容器。
#[derive(Debug, Default, Clone)]
struct SourceEvidence {
    msg_id: Option<String>,
    turn_id: Option<String>,
}

/// 并存候选上限（互相无共享 ID 的来源数有界；真实流一轮只有一个收尾）。
const SNAPSHOTS_LIMIT: usize = 4;
/// 归属证据记录上限（r10-P2-2：溢出只限制依赖未完备归属的路径——补
/// turn 与冲突证明；长度在证据入口独立归约或待判，不受该容量影响）。
const SOURCE_EVIDENCE_LIMIT: usize = 16;

#[derive(Debug, Default)]
struct StreamState {
    text: String,
    reasoning: Option<String>,
    done: bool,
    business_error: bool,
    error: Option<WebErrorKind>,
    vendor_stop: Option<String>,
    /// 是否已通过 type=6 增量交付过**非空白正文**（去空白判定，纯空白增量
    /// 不关门）。closing type=2 的兜底交付延迟到终态归约。
    text_chunked: bool,
    /// assistant 聚合帧候选（r4-P1-1/r5-P0-2）：共享 msg_id 且兼容唯一才
    /// 归并正文/思考；其余按来源自立候选（有界，超限记录归属）。
    snapshots: Vec<Aggregation>,
    /// 被上限舍弃的候选归属（终态可证明与锚冲突才允许成功，r5-P0-1）。
    overflow_records: Vec<OverflowRecord>,
    overflow_records_full: bool,
    /// 同消息归属证据（r9-P2-2）：只保存 ID 维度，供候选/弃载补齐与冲突
    /// 证明；长度在证据入口即时归约或待判，不依赖该容器。
    source_evidence: Vec<SourceEvidence>,
    source_evidence_full: bool,
    /// 溢出（未保存）的有效 msg/turn 证据条数（r11-P1，封顶 2 *
    /// SNAPSHOTS_LIMIT）：冲突限额用「淘汰其余组的最少条数 ≤ 溢出条数」
    /// 判断消解方向是否可达。
    /// 未知溢出对的待判计数（r14-P1-2）：双维溢出帧的对 ID 在前缀/留存
    /// 均不可读时入列（去重），长度即淘汰预算；候选准入使其可读后移除；
    /// 封顶（2 * SNAPSHOTS_LIMIT）后保守不再移除。
    pending_overflow: Vec<(String, String)>,
    /// 待判计数已封顶（r14-P1-2：封顶后不再移除待判对）。
    source_evidence_overflow_capped: bool,
    /// 候选准入保留的溢出双维归属（r13-P0：按 (msg, turn) 去重、有界；候
    /// 选被锚淘汰后记录仍在，终态补 turn/判歧义与证据前缀合读）。
    retained_overflow: Vec<(String, String)>,
    /// 锚 msg 未知时锁存的匿名长度（r8-P0-1）：锚定后按 msg 规则归约。
    pending_anonymous_length: bool,
    /// 锚 msg 未知时有界待判的显式长度（r8-P0-1）：锚定后同 msg → 长度，
    /// 异 msg → 忽略；容量满 → 无法再保存待判 → 流不完整阻止成功。
    pending_explicit_lengths: Vec<String>,
    pending_explicit_full: bool,
    /// 终态解析出的候选（[`resolve_candidate`]），交付共用。
    resolved: Option<Aggregation>,
    /// 超限且无法证明安全 / 证据溢出且交付依赖未完备归属（r7-P0-1/P1-1，
    /// r11-P2：仅归属依赖路径会因证据溢出触发限额）：本地限额，禁止成功
    /// 落库。
    limit_exceeded: bool,
    /// 存在无法排除属于当前答复的长度信号（r7-P0-3）：流不完整，阻止
    /// 成功落库。
    stream_incomplete: bool,
    /// assistant 增量流自带的消息/轮次标识（与候选帧做冲突核对，r2-P0-1）。
    reply_msg_id: Option<String>,
    reply_turn_id: Option<String>,
}

impl StreamState {
    fn apply(&mut self, value: &Value, on_text: &OnText, on_reasoning: &OnReasoning) {
        // 顶层请求级失败信号优先（§15.6）：任何帧的 finish_reason/error 都
        // 归约，不受归属门限制。
        if self.vendor_stop.is_none() && util::length_stop(value) {
            self.vendor_stop = Some("length".to_string());
        }
        if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
            self.business_error = true;
            let message = error.get("message").and_then(Value::as_str).unwrap_or("");
            self.error = Some(util::classify_code(message).unwrap_or(WebErrorKind::Forbidden));
            return;
        }
        let kind = value.get("type").and_then(Value::as_i64).unwrap_or(0);
        match kind {
            6 => {
                let Some(chunk) = value.get("agent_message_chunk") else {
                    return;
                };
                // 只认显式 assistant 对象（r2-P0-1）：tool / 缺角色 / 非字符串
                // 角色的 finish 不是厂商明确完成（§15.6）——既不交付内容也不
                // 推进完成态；user 回声一并拒绝。
                if chunk.get("role").and_then(Value::as_str) != Some("assistant") {
                    return;
                }
                // 帧标识：外层优先、内层兜底（两层同键显式冲突整帧拒收）。
                let (frame_msg_id, frame_turn_id) = match frame_ids(value, Some(chunk)) {
                    Some(ids) => ids,
                    None => return,
                };
                // 答复锚定（r4-P0-1）：候选锚先整体核对——两个维度都与当前帧
                // 兼容才提交锚定；冲突帧不得在缺失维度写入自己的 ID。
                let frame_msg = frame_msg_id.clone();
                let frame_turn = frame_turn_id.clone();
                let frame_msg = frame_msg.as_deref();
                let frame_turn = frame_turn.as_deref();
                let candidate_msg = self.reply_msg_id.as_deref().or(frame_msg);
                let candidate_turn = self.reply_turn_id.as_deref().or(frame_turn);
                if ids_conflict(candidate_msg, frame_msg)
                    || ids_conflict(candidate_turn, frame_turn)
                {
                    return;
                }
                let anchored_new_dimension = self.reply_msg_id.is_none() && frame_msg.is_some()
                    || self.reply_turn_id.is_none() && frame_turn.is_some();
                let anchored_new_msg = self.reply_msg_id.is_none() && frame_msg.is_some();
                if self.reply_msg_id.is_none() {
                    self.reply_msg_id = frame_msg_id;
                }
                if self.reply_turn_id.is_none() {
                    self.reply_turn_id = frame_turn_id;
                }
                // 锚补齐新维度后，淘汰与锚显式冲突的暂存候选（r4-P1-1）。
                if anchored_new_dimension {
                    self.purge_conflicting_snapshots();
                }
                // 锚 msg 刚锚定（一次性，r9-P2-2）：归约并消费锁存的待判长度
                // （r8-P0-1）；锚定后长度走证据入口即时归约，不再重复检查。
                if anchored_new_msg {
                    let latched = std::mem::take(&mut self.pending_explicit_lengths);
                    for id in &latched {
                        self.reduce_length_by_msg(Some(id));
                    }
                    if self.pending_explicit_full {
                        self.stream_incomplete = true;
                    }
                    self.pending_explicit_full = false;
                    if self.pending_anonymous_length {
                        self.reduce_length_by_msg(None);
                        self.pending_anonymous_length = false;
                    }
                }
                // chunk 嵌入长度在完整归属校验之后归约（r4-P1-2）：chunk 即
                // 当前答复的增量流，其截断信号优先于成功（§15.6）。
                if self.vendor_stop.is_none() && util::length_stop(chunk) {
                    self.vendor_stop = Some("length".to_string());
                }
                if let Some(text) = chunk.get("thinking_content").and_then(Value::as_str) {
                    if !text.is_empty() {
                        self.reasoning
                            .get_or_insert_with(String::new)
                            .push_str(text);
                        on_reasoning(text);
                    }
                }
                if let Some(text) = chunk.get("msg_content").and_then(Value::as_str) {
                    if !text.is_empty() {
                        // 关门用去空白口径（r1-P1-1）：纯空白增量不算「已交付
                        // 正文」，否则会关掉聚合兜底又拿不出可读文本。
                        if !text.trim().is_empty() {
                            self.text_chunked = true;
                        }
                        self.text.push_str(text);
                        on_text(text);
                    }
                }
                if chunk
                    .get("finish")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    self.done = true;
                }
            }
            2 => {
                let Some(message) = value.get("agent_message") else {
                    return;
                };
                // 只认结构合法的 assistant 聚合帧（显式 role + 对象体）：
                // null / 空对象 / 缺角色 / tool 等既不交付也不当任何信号
                // （r1-P0-2：无效帧不得放行半截正文成 Completed）。user 回声
                // 与其它角色一并在此拒绝。
                if message.get("role").and_then(Value::as_str) != Some("assistant") {
                    return;
                }
                // 帧标识：外层优先、内层兜底（两层同键显式冲突整帧拒收）。
                let (msg_id, turn_id) = match frame_ids(value, Some(message)) {
                    Some(ids) => ids,
                    None => return,
                };
                let length_stop = util::length_stop(message);
                // 来源证据先于一切弃载路径（r7-P0-1/P0-3）：空白载荷仅带 ID、
                // 锚拒收、超限丢弃的帧都保留归属；长度信号入口即时归约/锁存。
                let pair_is_pending =
                    self.record_evidence(msg_id.clone(), turn_id.clone(), length_stop);
                let incoming = Aggregation {
                    content: message
                        .get("msg_content")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    thinking: message
                        .get("thinking_content")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    msg_id,
                    turn_id,
                    originally_missing_turn: false,
                    ambiguous: false,
                    content_from_missing_turn: false,
                    thinking_from_missing_turn: false,
                };
                // 全空白帧不入候选（r2-P1-2）：空候选占位会把真正的收尾正文
                // 挡在门外（长度/归属已入证据）。
                if incoming.content.trim().is_empty() && incoming.thinking.trim().is_empty() {
                    return;
                }
                // 归属校验先于候选（r3-P0-1）：已锚定答复时，显式冲突的候选
                // 整帧丢弃——其他消息/轮次的正文绝不入候选。
                if ids_conflict(self.reply_msg_id.as_deref(), incoming.msg_id.as_deref())
                    || ids_conflict(self.reply_turn_id.as_deref(), incoming.turn_id.as_deref())
                {
                    return;
                }
                self.admit_candidate(incoming, pair_is_pending);
            }
            10 => {}
            _ => {
                let status = value
                    .get("status")
                    .or_else(|| value.get("statusInfo").and_then(|info| info.get("code")))
                    .and_then(Value::as_i64);
                if status == Some(3) {
                    self.business_error = true;
                    self.error.get_or_insert(WebErrorKind::Forbidden);
                }
            }
        }
    }

    /// 候选准入（r5-P0-2/r7-P0-2）：归并只发生在「兼容（两维无显式冲突）+
    /// 共享显式 msg_id + 兼容候选唯一」的既有候选上，且**只合并正文/思考**——
    /// 归属维度保持准入原值，终态用证据统一补齐/淘汰（r7-P0-2：准入补维度
    /// 会掩盖来源矛盾）。
    fn admit_candidate(&mut self, incoming: Aggregation, pair_is_pending: bool) {
        let mut compatible = 0usize;
        let mut merge_index: Option<usize> = None;
        for (index, existing) in self.snapshots.iter().enumerate() {
            if ids_conflict(existing.msg_id.as_deref(), incoming.msg_id.as_deref())
                || ids_conflict(existing.turn_id.as_deref(), incoming.turn_id.as_deref())
            {
                continue;
            }
            compatible += 1;
            let shared_msg = existing
                .msg_id
                .as_deref()
                .zip(incoming.msg_id.as_deref())
                .is_some_and(|(a, b)| a == b);
            // 原始 turn 相同（含双方均缺失）才可归并（r8-P0-2）：显式 turn
            // 与缺 turn 的载荷各自保留原始归属，终态统一补齐/淘汰后再归并。
            let same_turn = match (existing.turn_id.as_deref(), incoming.turn_id.as_deref()) {
                (None, None) => true,
                (Some(a), Some(b)) => a == b,
                _ => false,
            };
            if shared_msg && same_turn && merge_index.is_none() {
                merge_index = Some(index);
            }
        }
        // 待判中的对 ID 经候选准入变得可读（r14-P1-2/r15-P1）。
        let retained_pair = match (
            pair_is_pending,
            incoming.msg_id.clone(),
            incoming.turn_id.clone(),
        ) {
            (true, Some(msg), Some(turn)) => Some((msg, turn)),
            _ => None,
        };
        if let (Some(index), 1) = (merge_index, compatible) {
            let existing = &mut self.snapshots[index];
            // 准入只归并相同原始 turn 的载荷（r8-P0-2）；逐字段来源不在
            // 准入记录（r10-P2-1），终态由首份非空循环唯一赋值。
            if existing.content.trim().is_empty() && !incoming.content.trim().is_empty() {
                existing.content = incoming.content;
            }
            if existing.thinking.trim().is_empty() && !incoming.thinking.trim().is_empty() {
                existing.thinking = incoming.thinking;
            }
            if let Some((msg, turn)) = &retained_pair {
                self.retaining_overflowed_record(msg, turn);
            }
            return;
        }
        if self.snapshots.len() < SNAPSHOTS_LIMIT {
            let mut incoming = incoming;
            // 准入 turn 缺失 = 显式 msg 且缺 turn（r11-P2：匿名或仅有 turn
            // 的候选无法按同 msg 证据补齐，归属不随后续证据变化，视同可证明
            // 候选）。
            incoming.originally_missing_turn =
                incoming.msg_id.is_some() && incoming.turn_id.is_none();
            self.snapshots.push(incoming);
            if let Some((msg, turn)) = &retained_pair {
                self.retaining_overflowed_record(msg, turn);
            }
            return;
        }
        // 上限无法归并的超限（r5-P0-1）：只记录被舍弃候选的归属 ID；长度
        // 已在证据入口即时归约或待判（r8-P0-1），与该记录无关（r10-P2-2）。
        if self.overflow_records.len() < SOURCE_EVIDENCE_LIMIT {
            self.overflow_records.push(OverflowRecord {
                msg_id: incoming.msg_id,
                turn_id: incoming.turn_id,
            });
        } else {
            self.overflow_records_full = true;
        }
    }

    /// 证据入口（r10-P2-2）：归属容器只存 ID（有界；溢出只限制依赖未
    /// 完备归属的路径），长度信号作为参数即时处理（r8-P0-1）——
    /// 锚 msg 已知按 msg 规则归约，未知时锁存待判（匿名置位 / 显式有界
    /// 去重），锚定后统一归约，待判无法保存时阻止成功。
    /// 返回「对 ID 仍不可读且已在待判列表中」（r14-P1-2/r16-P2-2）：含本
    /// 帧新入列；前缀或留存命中优先返回 false；封顶后名单可保留已留存的
    /// 对，准入后只在未封顶时扣减预算。
    fn record_evidence(
        &mut self,
        msg_id: Option<String>,
        turn_id: Option<String>,
        length_stop: bool,
    ) -> bool {
        if length_stop {
            match self.reply_msg_id.as_deref() {
                Some(_) => {
                    // 锚 msg 已知：按 msg 规则即时归约（同源/异源/匿名不可
                    // 排除）。
                    self.reduce_length_by_msg(msg_id.as_deref());
                }
                None => {
                    // 锚 msg 未知：锁存待判。
                    match msg_id.as_deref() {
                        None => self.pending_anonymous_length = true,
                        Some(id) => {
                            if !self.pending_explicit_lengths.iter().any(|m| m == id) {
                                if self.pending_explicit_lengths.len() < SOURCE_EVIDENCE_LIMIT {
                                    self.pending_explicit_lengths.push(id.to_string());
                                } else {
                                    self.pending_explicit_full = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        // 归属证据照常有界保存（长度判定不依赖该容器是否填满，r8-P0-1）。
        if self.source_evidence.len() < SOURCE_EVIDENCE_LIMIT {
            self.source_evidence
                .push(SourceEvidence { msg_id, turn_id });
            false
        } else {
            self.source_evidence_full = true;
            // 双维溢出帧：对 ID 仍不可读且已在待判列表中时返回 true，含
            // 本帧新入列；前缀或留存命中优先返回 false；封顶后名单可保留
            // 已留存的对，准入后只在未封顶时扣减预算（r14-P1-2/r15-P1/
            // r16-P2-2）。封顶时未入列的新对返回 false，准入不得把它写入
            // 留存表。
            if let (Some(msg), Some(turn)) = (msg_id.as_deref(), turn_id.as_deref()) {
                let pair = (msg.to_string(), turn.to_string());
                let known = self.source_evidence.iter().any(|evidence| {
                    evidence.msg_id.as_deref() == Some(msg)
                        && evidence.turn_id.as_deref() == Some(turn)
                }) || self.retained_overflow.contains(&pair);
                if !known && !self.pending_overflow.contains(&pair) {
                    if self.pending_overflow.len() < 2 * SNAPSHOTS_LIMIT {
                        self.pending_overflow.push(pair);
                        return true;
                    }
                    self.source_evidence_overflow_capped = true;
                    return false;
                }
                return !known;
            }
            false
        }
    }

    /// 按 msg 规则归约单个长度信号（r8-P0-1）：同源 → vendor_stop；
    /// 显式异源 → 忽略；任一缺失 → stream_incomplete。
    fn reduce_length_by_msg(&mut self, msg_id: Option<&str>) {
        match (msg_id, self.reply_msg_id.as_deref()) {
            (Some(a), Some(b)) if a == b => {
                if self.vendor_stop.is_none() {
                    self.vendor_stop = Some("length".to_string());
                }
            }
            (Some(_), Some(_)) => {}
            _ => self.stream_incomplete = true,
        }
    }

    /// 淘汰与当前锚显式冲突的暂存候选（r4-P1-1）。
    fn purge_conflicting_snapshots(&mut self) {
        let msg = self.reply_msg_id.as_deref();
        let turn = self.reply_turn_id.as_deref();
        self.snapshots.retain(|snapshot| {
            !ids_conflict(msg, snapshot.msg_id.as_deref())
                && !ids_conflict(turn, snapshot.turn_id.as_deref())
        });
    }

    /// 证据归属补齐（r7-P0-2）：共享显式 msg_id 的证据把唯一 turn 补进缺
    /// turn 的候选/弃载记录；证据 turn 互相矛盾 → 该记录标记歧义。
    fn evidence_fill_turn(
        &self,
        msg_id: Option<&str>,
        turn_id: Option<&str>,
    ) -> (Option<String>, bool) {
        if turn_id.is_some() || msg_id.is_none() {
            return (turn_id.map(str::to_string), false);
        }
        let shared_turns: std::collections::BTreeSet<String> = self
            .source_evidence
            .iter()
            .filter_map(|evidence| {
                if evidence.msg_id.as_deref() == msg_id {
                    evidence.turn_id.clone()
                } else {
                    None
                }
            })
            // r13-P0/P1：候选保留的溢出双维归属与前缀合读——候选被锚淘汰
            // 后记录仍在，终态照常补 turn/判歧义。
            .chain(self.retained_overflow.iter().filter_map(|(msg, turn)| {
                if Some(msg.as_str()) == msg_id {
                    Some(turn.clone())
                } else {
                    None
                }
            }))
            .collect();
        match shared_turns.len() {
            1 => (shared_turns.into_iter().next(), false),
            0 => (None, false),
            _ => (None, true),
        }
    }

    /// 弃载记录与锚的冲突判定（r8-P0-4/P1-1）：先用原始显式维度直接对照
    /// 锚（显式异 msg 即可证明冲突，与 turn 证据歧义无关）；只能靠推断
    /// turn 排除时，要求该 msg 的证据完整且唯一——证据满标记生效期间不
    /// 使用前缀推断。
    fn overflow_record_provably_conflicting(&self, record: &OverflowRecord) -> bool {
        // 原始显式冲突优先（r8-P1-1）：msg 或 turn 任一维度与锚显式不同。
        if ids_conflict(self.reply_msg_id.as_deref(), record.msg_id.as_deref())
            || ids_conflict(self.reply_turn_id.as_deref(), record.turn_id.as_deref())
        {
            return true;
        }
        // 原始维度不足（msg 或 turn 缺失）才尝试证据推断；证据容量曾耗尽
        // 时前缀推断不构成完整证明（r8-P0-4）。
        if self.source_evidence_full {
            return false;
        }
        let (filled_turn, ambiguous) =
            self.evidence_fill_turn(record.msg_id.as_deref(), record.turn_id.as_deref());
        if ambiguous {
            return false; // 无法确认归属 → 不能证明安全。
        }
        ids_conflict(self.reply_msg_id.as_deref(), record.msg_id.as_deref())
            || ids_conflict(self.reply_turn_id.as_deref(), filled_turn.as_deref())
    }

    /// 终态归约（读流结束后调用一次，先于成功门；r7 重构，r9-P1 收口）：
    /// 1) 证据补齐候选缺失 turn → 锚过滤 → 歧义过滤 → 按帧序为正文/思考
    ///    各取第一份非空归并出 resolved（r8-P0-3），并记录各自胜出候选的
    ///    原始 turn 状态（r9-P1-1）；
    /// 2) 长度已在证据入口/锚定回调按 msg 规则即时归约（r8-P0-1）；锚 msg
    ///    始终未知时，锁存的待判长度在终态统一归约；
    /// 3) limit：弃载记录不可证明冲突 / 记录容量耗尽 / 实际补位字段依赖缺
    ///    失 turn 且仍有未知的有效双维证据溢出（r9-P1-1/r12-P1-1）/ 候选互
    ///    斥且存在可补位组合、淘汰其余组的最少有效证据条数不超过溢出预算
    ///    （r10/r11-P1）/ 兼容组合本身依赖未完备归属（r12-P0）→ 本地限额。
    ///
    /// 内部终态优先级：业务错误 > 本地限额 > 流不完整 > 完成（r7-P1-1）。
    fn resolve_candidate(&mut self) {
        let candidates = std::mem::take(&mut self.snapshots);
        // 证据补齐（缺失 turn）后再过锚。
        let compatible: Vec<Aggregation> = candidates
            .into_iter()
            .map(|mut snapshot| {
                if snapshot.originally_missing_turn {
                    let (filled, ambiguous) =
                        self.evidence_fill_turn(snapshot.msg_id.as_deref(), None);
                    snapshot.turn_id = filled;
                    snapshot.ambiguous = ambiguous;
                }
                snapshot
            })
            .filter(|snapshot| {
                !ids_conflict(self.reply_msg_id.as_deref(), snapshot.msg_id.as_deref())
                    && !ids_conflict(self.reply_turn_id.as_deref(), snapshot.turn_id.as_deref())
            })
            .filter(|snapshot| !snapshot.ambiguous)
            .collect();
        let mut conflict_limit = false;
        let mut unproven_combo_limit = false;
        let resolved = if compatible.is_empty() {
            None
        } else {
            // 两两兼容才可归并；互斥 → 无法区分，不交付。
            let mut conflicted = false;
            for i in 0..compatible.len() {
                for j in (i + 1)..compatible.len() {
                    if ids_conflict(
                        compatible[i].msg_id.as_deref(),
                        compatible[j].msg_id.as_deref(),
                    ) || ids_conflict(
                        compatible[i].turn_id.as_deref(),
                        compatible[j].turn_id.as_deref(),
                    ) {
                        conflicted = true;
                    }
                }
            }
            if conflicted {
                // r10/r11-P1：证据满时按「可交付组合 + 淘汰代价」判定未
                // 决冲突。可证明候选（归属不随同 msg 的 turn 证据变化）必须
                // 保留；它们之间已有的显式冲突维持既有语义（不交付、不限
                // 额）。其余情形：组合 = 可证明全集 ∪（零个或一个与它兼容
                // 的未决 msg 组），若其载荷会实际补位（正文未增量交付 / 思
                // 考现有增量空白），且淘汰其余组所需的最少证据条数不超过溢
                // 出条数 → 消解方向无法确认 → 本地限额；否则维持既有成功/
                // 空答复语义。
                if self.source_evidence_full {
                    let certain: Vec<&Aggregation> = compatible
                        .iter()
                        .filter(|agg| !agg.originally_missing_turn)
                        .collect();
                    let certain_conflicted = (0..certain.len()).any(|i| {
                        (i + 1..certain.len()).any(|j| {
                            ids_conflict(certain[i].msg_id.as_deref(), certain[j].msg_id.as_deref())
                                || ids_conflict(
                                    certain[i].turn_id.as_deref(),
                                    certain[j].turn_id.as_deref(),
                                )
                        })
                    });
                    if !certain_conflicted {
                        // 可证明全集的合并交付（帧序首份非空）。
                        let mut merged_certain = Aggregation::default();
                        for agg in &certain {
                            if merged_certain.content.trim().is_empty()
                                && !agg.content.trim().is_empty()
                            {
                                merged_certain.content = agg.content.clone();
                            }
                            if merged_certain.thinking.trim().is_empty()
                                && !agg.thinking.trim().is_empty()
                            {
                                merged_certain.thinking = agg.thinking.clone();
                            }
                        }
                        let certain_fillable = self.payload_could_fill(&merged_certain);
                        // 未决候选按显式 msg 分组（r11-P1）：同组共享推断
                        // turn，一起通过或一起被排除；组内载荷按帧序合并。
                        let mut groups: Vec<(&str, Vec<&Aggregation>)> = Vec::new();
                        for agg in compatible.iter().filter(|agg| agg.originally_missing_turn) {
                            let msg = agg.msg_id.as_deref().unwrap_or("");
                            if let Some(entry) = groups.iter_mut().find(|(m, _)| *m == msg) {
                                entry.1.push(agg);
                            } else {
                                groups.push((msg, vec![agg]));
                            }
                        }
                        let mut combo_limit = false;
                        // 组合 0：保留可证明全集，淘汰全部未决组。
                        if certain_fillable {
                            let total: usize = groups
                                .iter()
                                .map(|(_, group)| self.group_elimination_cost(group))
                                .sum();
                            if total <= self.pending_overflow.len() {
                                combo_limit = true;
                            }
                        }
                        // 组合 G：额外保留一个与全集兼容的未决组，淘汰其余组。
                        if !combo_limit {
                            for (index, (_, group)) in groups.iter().enumerate() {
                                if !group_coexists(group, &certain) {
                                    continue;
                                }
                                let mut group_merged = Aggregation::default();
                                for agg in group {
                                    if group_merged.content.trim().is_empty()
                                        && !agg.content.trim().is_empty()
                                    {
                                        group_merged.content = agg.content.clone();
                                    }
                                    if group_merged.thinking.trim().is_empty()
                                        && !agg.thinking.trim().is_empty()
                                    {
                                        group_merged.thinking = agg.thinking.clone();
                                    }
                                }
                                if !(certain_fillable || self.payload_could_fill(&group_merged)) {
                                    continue;
                                }
                                let rest: usize = groups
                                    .iter()
                                    .enumerate()
                                    .filter(|(other, _)| *other != index)
                                    .map(|(_, (_, other_group))| {
                                        self.group_elimination_cost(other_group)
                                    })
                                    .sum();
                                if rest <= self.pending_overflow.len() {
                                    combo_limit = true;
                                    break;
                                }
                            }
                        }
                        if combo_limit {
                            conflict_limit = true;
                        }
                    }
                }
                None
            } else {
                // 按入帧顺序为正文/思考各取第一份非空（r8-P0-3：不按
                // missing-turn 排序，后到帧不得覆盖首份合法载荷），并记录
                // 胜出候选的原始 turn 状态（r9-P1-1）。
                // r12-P0：兼容组合本身依赖未完备归属——答复无 turn 锚、有效
                // 证据已溢出、集合中同时存在 turn 未经已保存归属证据（前
                // 缀/留存合读）补齐的未决候选与显式 turn 候选：溢出的异 turn
                // 证据可能使两者互斥，消解方向无法确认；归并结果会实际补位
                // 时按本地限额拒绝。
                let unproven_combo = self.reply_turn_id.is_none()
                    && !self.pending_overflow.is_empty()
                    && compatible
                        .iter()
                        .any(|agg| agg.originally_missing_turn && agg.turn_id.is_none())
                    && compatible.iter().any(|agg| agg.turn_id.is_some());
                let mut merged = Aggregation::default();
                for agg in compatible {
                    if merged.content.trim().is_empty() && !agg.content.trim().is_empty() {
                        merged.content = agg.content;
                        merged.content_from_missing_turn = agg.originally_missing_turn;
                    }
                    if merged.thinking.trim().is_empty() && !agg.thinking.trim().is_empty() {
                        merged.thinking = agg.thinking;
                        merged.thinking_from_missing_turn = agg.originally_missing_turn;
                    }
                    if merged.msg_id.is_none() {
                        merged.msg_id = agg.msg_id;
                    }
                    if merged.turn_id.is_none() {
                        merged.turn_id = agg.turn_id;
                    }
                }
                if unproven_combo && self.payload_could_fill(&merged) {
                    unproven_combo_limit = true;
                }
                Some(merged)
            }
        };
        self.resolved = resolved;
        // 长度归约已在 record_evidence/锚定回调里按 msg 规则即时完成
        // （r8-P0-1）；锚 msg 始终未知时，锁存的待判长度在终态统一归约。
        if self.reply_msg_id.is_none()
            && (self.pending_anonymous_length || !self.pending_explicit_lengths.is_empty())
        {
            self.stream_incomplete = true;
        }
        if self.pending_explicit_full && self.reply_msg_id.is_none() {
            self.stream_incomplete = true;
        }
        // 本地限额（r8-P0-4/P1-1 + r9-P1 + r12：终态计算，先于成功门）。
        // - 弃载记录：先核对原始显式冲突（与锚已知维度直接比对）；只能靠
        //   推断 turn 排除时，要求证据对该 msg 完整且唯一——证据满标记生效
        //   期间不使用前缀推断。
        // - 交付范围一致性（r9-P1-1/r12-P1-1）：只有实际会补位（正文未增量
        //   交付 / 思考现有增量空白，与 deliver_resolved 同条件）且字段来自
        //   缺失 turn 候选、且有效证据确已溢出（仅 turn/仅 msg/匿名溢出无法
        //   改变归属，不计入）才限额；未胜出的候选不再误触。
        // - 候选互斥时，存在可补位组合且淘汰其余组的最少有效证据条数不超
        //   过可用溢出预算 → 限额（r10/r11-P1）。
        // - 兼容组合本身依赖未完备归属（r12-P0）→ 限额。
        let limit = self.overflow_records_full
            || conflict_limit
            || unproven_combo_limit
            || self
                .overflow_records
                .iter()
                .any(|record| !self.overflow_record_provably_conflicting(record))
            || !self.pending_overflow.is_empty()
                && self
                    .resolved
                    .as_ref()
                    .is_some_and(|resolved| self.delivery_depends_on_missing_turn(resolved));
        if limit {
            self.limit_exceeded = true;
        }
    }

    /// 正文补位判据（r10-P2-1）：与 `deliver_resolved` 共用同一实现——
    /// 增量未交付过非空白正文且候选正文非空白。
    fn content_could_fill(&self, content: &str) -> bool {
        !self.text_chunked && !content.trim().is_empty()
    }

    /// 思考补位判据（r10-P2-1）：与 `deliver_resolved` 共用同一实现——
    /// 现有增量为空白且候选思考非空白。
    fn thinking_could_fill(&self, thinking: &str) -> bool {
        self.reasoning
            .as_deref()
            .is_none_or(|text| text.trim().is_empty())
            && !thinking.trim().is_empty()
    }

    /// 补位可能（r9-P1-2/r10-P2-1）：候选载荷是否会实际补进交付。
    fn payload_could_fill(&self, agg: &Aggregation) -> bool {
        self.content_could_fill(&agg.content) || self.thinking_could_fill(&agg.thinking)
    }

    /// 交付依赖缺失 turn（r9-P1-1）：resolved 的正文/思考实际会补位，且该
    /// 字段来自缺失 turn 的候选。
    fn delivery_depends_on_missing_turn(&self, resolved: &Aggregation) -> bool {
        (resolved.content_from_missing_turn && self.content_could_fill(&resolved.content))
            || (resolved.thinking_from_missing_turn && self.thinking_could_fill(&resolved.thinking))
    }

    /// 未决 msg 组的淘汰代价（r11-P1）：已有答复 turn 锚或组内已有经已保
    /// 存归属证据补齐的唯一 turn 时，一条证据（异 turn → 锚冲突/歧义）即可
    /// 淘汰；两者都缺失需两条不同 turn 才能判歧义。
    fn group_elimination_cost(&self, group: &[&Aggregation]) -> usize {
        let turn_known =
            self.reply_turn_id.is_some() || group.first().is_some_and(|agg| agg.turn_id.is_some());
        if turn_known {
            1
        } else {
            2
        }
    }

    /// 溢出记录成为已知证据（r12-P1-2）：候选保留了双维 ID，从淘汰预算中
    /// 扣减；预算封顶后不再扣减。
    fn retaining_overflowed_record(&mut self, msg_id: &str, turn_id: &str) {
        let pair = (msg_id.to_string(), turn_id.to_string());
        if !self.retained_overflow.contains(&pair) {
            if self.retained_overflow.len() < 2 * SNAPSHOTS_LIMIT {
                self.retained_overflow.push(pair.clone());
            } else {
                // 归属无法保存 → 待判计数保留（r13-P0/r14-P1-1）。
                return;
            }
        }
        // 该对 ID 已可供终态读取 → 移除其待判计数；封顶后保守不移除。
        if !self.source_evidence_overflow_capped {
            self.pending_overflow.retain(|saved| *saved != pair);
        }
    }

    /// 成功归约后的交付（读流结束后调用一次；r1-P0-2/r2-P1-1/r3-P1-1）：
    /// 正文/思考按「最终正文非空白」外发一次；正文仍空时两个聚合回调都不
    /// 执行（思考保留在回复里供 EmptyAnswer 归因文案）。
    fn deliver_resolved(mut self, on_text: &OnText, on_reasoning: &OnReasoning) -> Self {
        let Some(agg) = self.resolved.take() else {
            return self;
        };
        let mut pending_text: Option<String> = None;
        if self.content_could_fill(&agg.content) {
            self.text.push_str(&agg.content);
            pending_text = Some(agg.content);
        }
        let mut pending_thinking: Option<String> = None;
        if self.thinking_could_fill(&agg.thinking) {
            self.reasoning
                .get_or_insert_with(String::new)
                .push_str(&agg.thinking);
            pending_thinking = Some(agg.thinking);
        }
        if self.text.trim().is_empty() {
            return self; // 正文仍空：两个聚合回调都不执行。
        }
        if let Some(text) = pending_text {
            on_text(&text);
        }
        if let Some(thinking) = pending_thinking {
            on_reasoning(&thinking);
        }
        self
    }
}

/// 被上限舍弃的候选的归属 ID（r10-P2-2：长度不在此处，证据入口独立处理）。
#[derive(Debug, Default, Clone)]
struct OverflowRecord {
    msg_id: Option<String>,
    turn_id: Option<String>,
}

/// 两份显式标识（都非缺省）不相等才算冲突；任一侧缺失 = 无法核对，不冲突。
fn ids_conflict(a: Option<&str>, b: Option<&str>) -> bool {
    matches!((a, b), (Some(x), Some(y)) if x != y)
}

/// 帧标识读取（r5-P0-2）：外层与容器层（type=6 的 agent_message_chunk /
/// type=2 的 agent_message）都读，外层优先、内层兜底；两层同键显式冲突时
/// 返回 None（整帧拒收）。
fn frame_ids(value: &Value, container: Option<&Value>) -> Option<(Option<String>, Option<String>)> {
    let outer_msg = value
        .get("msg_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let outer_turn = value
        .get("turn_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let (inner_msg, inner_turn) = container
        .map(|container| {
            (
                container
                    .get("msg_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty()),
                container
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty()),
            )
        })
        .unwrap_or((None, None));
    if ids_conflict(outer_msg, inner_msg) || ids_conflict(outer_turn, inner_turn) {
        return None;
    }
    Some((
        outer_msg.or(inner_msg).map(str::to_string),
        outer_turn.or(inner_turn).map(str::to_string),
    ))
}

/// 未决 msg 组与可证明全集的共存判定（r11-P1）：组代表维度与全集两两无
/// 显式冲突（组内成员共享归属维度）。
fn group_coexists(group: &[&Aggregation], certain: &[&Aggregation]) -> bool {
    let Some(rep) = group.first() else {
        return false;
    };
    certain.iter().all(|a| {
        !ids_conflict(rep.msg_id.as_deref(), a.msg_id.as_deref())
            && !ids_conflict(rep.turn_id.as_deref(), a.turn_id.as_deref())
    })
}

/// 聚合候选的交付入口（r2-P1-1/r7-P1-1）：先终态归约（候选解析、证据长度
/// 归约、限额判定——内部优先级业务错误 > 本地限额 > 流不完整 > 完成），
/// 再只在成功归约（Completed 且无长度/业务错误）时执行 deliver_resolved。
fn finalize_on_success(
    mut state: StreamState,
    on_text: &OnText,
    on_reasoning: &OnReasoning,
) -> StreamState {
    state.resolve_candidate();
    if end_state(&state) == StreamEnd::Completed
        && state.vendor_stop.is_none()
        && state.error.is_none()
    {
        state.deliver_resolved(on_text, on_reasoning)
    } else {
        state
    }
}

struct Fingerprint {
    wire: Vec<(String, String)>,
    signed: Vec<(String, String)>,
    unix_ms: i64,
}

fn fingerprint(token: &str, real_user_id: &str, region: &str) -> Fingerprint {
    let unix_ms = {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        (now.as_millis() / 1000 * 1000) as i64
    };
    let device_id: String = if real_user_id == "0" {
        "0".to_string()
    } else {
        // 官网语义（2026-12-05 实测）：query 里的 device_id 是 8 位**纯数字**
        // （页面每标签页随机生成，sessionStorage tab_device_id），服务器只验
        // 格式不绑定值——随机 8 位纯数字 200，`17`+17 位 hex（字母数字混排）
        // 被 message 端点拒 401（identity 端点不验，所以登录校验一直过）。
        // 这里按账号派生一个稳定的 8 位数字（同一账号同一"设备"）。
        let digest = util::md5_hex(real_user_id.as_bytes());
        let value = u32::from_be_bytes([
            u8::from_str_radix(&digest[0..2], 16).unwrap_or(0),
            u8::from_str_radix(&digest[2..4], 16).unwrap_or(0),
            u8::from_str_radix(&digest[4..6], 16).unwrap_or(0),
            u8::from_str_radix(&digest[6..8], 16).unwrap_or(0),
        ]);
        format!("{}", 10_000_000 + (value % 90_000_000))
    };
    // 顺序即协议（yy 依赖顺序，不能排序）。
    let ordered: Vec<(&str, Option<String>, Option<String>)> = vec![
        ("device_platform", Some("web".into()), Some("web".into())),
        ("biz_id", Some("3".into()), Some("3".into())),
        ("app_id", Some("3001".into()), Some("3001".into())),
        ("version_code", Some("22201".into()), Some("22201".into())),
        ("unix", Some(unix_ms.to_string()), Some(unix_ms.to_string())),
        (
            "timezone_offset",
            Some("28800".into()),
            Some("28800".into()),
        ),
        ("sys_language", Some("en".into()), Some("en".into())),
        ("lang", Some("en".into()), Some("en".into())),
        // wire 省略 → signed 用字面量 null
        ("uuid", None, Some("null".into())),
        ("device_id", Some(device_id.clone()), Some(device_id)),
        ("os_name", Some("Windows".into()), Some("Windows".into())),
        ("browser_name", Some("Chrome".into()), Some("Chrome".into())),
        ("device_memory", Some("16".into()), Some("16".into())),
        ("cpu_core_num", Some("8".into()), Some("8".into())),
        (
            "browser_language",
            Some("zh-CN".into()),
            Some("zh-CN".into()),
        ),
        (
            "browser_platform",
            Some("Win32".into()),
            Some("Win32".into()),
        ),
        (
            "user_id",
            Some(real_user_id.to_string()),
            Some(real_user_id.to_string()),
        ),
        ("op_ticket", None, Some("undefined".into())),
        ("screen_width", Some("1920".into()), Some("1920".into())),
        ("screen_height", Some("1080".into()), Some("1080".into())),
        (
            "token",
            if token.is_empty() {
                None
            } else {
                Some(token.to_string())
            },
            Some(if token.is_empty() {
                "null".to_string()
            } else {
                token.to_string()
            }),
        ),
        ("client", Some("web".into()), Some("web".into())),
        ("region", Some(region.into()), Some(region.into())),
    ];
    let mut wire = Vec::new();
    let mut signed = Vec::new();
    for (key, wire_value, signed_value) in ordered {
        if let Some(value) = wire_value {
            wire.push((key.to_string(), value));
        }
        if let Some(value) = signed_value {
            signed.push((key.to_string(), value));
        }
    }
    Fingerprint {
        wire,
        signed,
        unix_ms,
    }
}

#[allow(clippy::too_many_arguments)]
async fn signed_request(
    provider: &WebProvider,
    token: &str,
    real_user_id: &str,
    method: reqwest::Method,
    target: RequestHost,
    path: &str,
    body: Option<&Value>,
    stream: bool,
) -> Result<reqwest::Response> {
    provider.check_active()?;
    let endpoints = endpoints(provider.credential())?;
    let api = endpoints.api;
    let host = match target {
        RequestHost::Api => api,
        RequestHost::Stream => endpoints.stream,
    };
    let print = fingerprint(token, real_user_id, endpoints.region);
    let wire_query = util::query_string(&print.wire);
    let signed_query = util::query_string(&print.signed);
    let body_string = body.map(|value| value.to_string()).unwrap_or_default();
    let ts_s = print.unix_ms / 1000;
    let x_signature = util::md5_hex(format!("{ts_s}{SALT}{body_string}").as_bytes());
    let signed_target = format!("{path}?{signed_query}");
    let yy_body = if method == reqwest::Method::POST && !body_string.is_empty() {
        body_string.clone()
    } else {
        "{}".to_string()
    };
    let yy = util::md5_hex(
        format!(
            "{}_{}{}ooui",
            util::encode_uri_component(&signed_target),
            yy_body,
            util::md5_hex(print.unix_ms.to_string().as_bytes())
        )
        .as_bytes(),
    );

    let mut request = provider
        .client()
        .request(method, format!("{host}{path}?{wire_query}"))
        .headers(util::header_map(&[
            (
                "accept",
                if stream {
                    "text/event-stream, application/json, */*"
                } else {
                    "application/json, */*"
                },
            ),
            ("accept-language", "zh-CN"),
            ("content-type", "application/json"),
            ("origin", api),
            ("referer", &format!("{api}/")),
            ("user-agent", UA),
            ("token", token),
            ("x-timestamp", &ts_s.to_string()),
            ("x-signature", &x_signature),
            ("yy", &yy),
        ]));
    if let Some(body) = body {
        request = request.json(body);
    }
    request.send_with_cancel(provider.cancel_ref()).await
}

async fn discover_agent(provider: &WebProvider, token: &str, real_user_id: &str) -> Result<String> {
    provider.check_active()?;
    // `/config` 顺带创建 agent 记录（协议要求）。
    let _ = signed_request(
        provider,
        token,
        real_user_id,
        reqwest::Method::GET,
        RequestHost::Api,
        "/minimax-cloud/api/v1/config",
        None,
        false,
    )
    .await?;

    let response = signed_request(
        provider,
        token,
        real_user_id,
        reqwest::Method::GET,
        RequestHost::Api,
        "/minimax-cloud/api/v1/agent",
        None,
        false,
    )
    .await?;
    let value = util::read_json(response, "MiniMax", 256 * 1024).await?;
    let agents = value
        .get("agents")
        .and_then(Value::as_array)
        .or_else(|| value.get("data").and_then(Value::as_array))
        .ok_or_else(|| LlmError::BadResponse("MiniMax agent 列表缺失".to_string()))?;
    let pick = |role: &str| {
        agents.iter().find_map(|agent| {
            let agent_role = agent.get("agent_role").and_then(Value::as_str)?;
            if agent_role != role {
                return None;
            }
            let id = agent
                .get("name")
                .or_else(|| agent.get("id"))
                .and_then(|id| match id {
                    Value::String(text) => Some(text.clone()),
                    Value::Number(number) => Some(number.to_string()),
                    _ => None,
                })?;
            Some(id)
        })
    };
    for role in ["mavis", "general", "chat"] {
        if let Some(id) = pick(role) {
            return Ok(id);
        }
    }
    // 兜底：任何带 id 的 agent。
    agents
        .iter()
        .find_map(|agent| {
            agent
                .get("name")
                .or_else(|| agent.get("id"))
                .and_then(|id| match id {
                    Value::String(text) => Some(text.clone()),
                    Value::Number(number) => Some(number.to_string()),
                    _ => None,
                })
        })
        .ok_or_else(|| LlmError::Web {
            kind: WebErrorKind::Forbidden,
            message: "MiniMax 账号没有可用 agent".to_string(),
        })
}

async fn create_session(
    provider: &WebProvider,
    token: &str,
    real_user_id: &str,
    agent_id: &str,
) -> Result<String> {
    provider.check_active()?;
    let path = format!("/minimax-cloud/api/v1/agent/{agent_id}/session");
    let response = signed_request(
        provider,
        token,
        real_user_id,
        reqwest::Method::POST,
        // 2026-12-05 真机定案：建会话与其它 REST 一样在 **API host**——打
        // stream host 得 nginx 404（agent-stream 域不挂该路径），真机发送
        // 「HTTP 404」即此。只有 message 端点走 stream host（协议 §2.1/§5.4，
        // 双 host 对照实测：API host 200 + session_id，stream host 404）。
        RequestHost::Api,
        &path,
        // 协议 body：`{"agent_id","worktreeMode"}`（旧实现发 `{}`）。
        Some(&json!({"agent_id": agent_id, "worktreeMode": false})),
        false,
    )
    .await?;
    let value = util::read_json(response, "MiniMax", 128 * 1024).await?;
    let session = value
        .get("session_id")
        .or_else(|| value.get("sessionId"))
        .or_else(|| value.get("id"))
        .or_else(|| {
            value
                .get("data")
                .and_then(|data| data.get("session_id").or_else(|| data.get("id")))
        })
        .and_then(|id| id.as_str())
        .ok_or_else(|| LlmError::BadResponse("MiniMax 未返回 session_id".to_string()))?;
    // §19.2：路径参数必须是合法单路径段（不得含 / ? # 等）。
    if !is_single_path_segment(session) {
        return Err(LlmError::BadResponse(
            "MiniMax 返回的 session_id 不是合法路径段".to_string(),
        ));
    }
    Ok(session.to_string())
}

/// 单路径段：`[A-Za-z0-9_-]+`（vendor 返回的 id 进入 URL 路径前必须校验）。
fn is_single_path_segment(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

pub async fn refresh(_credential: &WebCredential) -> Result<WebCredential> {
    Err(LlmError::Web {
        kind: WebErrorKind::AuthExpired,
        message: "MiniMax 没有刷新接口，请重新登录".to_string(),
    })
}

pub async fn catalog(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Vec<WebModel>> {
    // r12-P2：目录端点同样不吃 "0" 哨兵——缺有效 ID 的存量凭据在发网前失败，
    // 刷新报错即保留已有目录/内置清单，等重登补齐。
    let real_user_id = chat_real_user_id(credential)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = signed_get(
        &client,
        credential,
        real_user_id,
        "/minimax-cloud/api/v1/config",
    )?
    .send_with_cancel(cancel)
    .await?;
    // HTTP 状态门在前（r2 评审）：先非 2xx 走统一状态分类，再严格有界读取
    // 正文——read_json 的截断式读取在「读到完整 JSON 后传输错误/超限」时
    // 会把前半截当完整响应发布成 live 快照；目录必须完整读取才允许替换旧
    // 快照。顺序不能反：非 2xx 的合法 JSON 体绝不能进入发布流程。
    if !response.status().is_success() {
        return Err(sse::error_status(response, "MiniMax").await);
    }
    let body = sse::read_body_strict(response, "MiniMax", 1024 * 1024).await?;
    let value = serde_json::from_str::<Value>(&body)
        .map_err(|_| LlmError::BadResponse("MiniMax 模型列表响应不可解析".to_string()))?;
    parse_config_catalog(&value)
}

/// /config 响应 → 目录（纯函数便于测试）。
///
/// 2026-12-05 真机实测（国内站重放）：/config 顶层键为
/// `models/beta/onboarding/ask_user_policy/base_resp`，`models` 是**顶层数组**
/// （条目含 model_id/display_name/context_limit/effort_options/
/// thinking_config/context_window_options，无 modalities）。旧解析读的
/// `providers[].config.models` 是 mcode 端点的形状（协议 §12.3），web
/// /config 上不存在 → 永远「模型列表为空」→ 选择器永远「模型列表未刷新」（2026-12-05 徽标文案已从「目录未刷新」改名）。
///
/// 条目严格校验（元宝轮同一原则）：缺 model_id / context_limit 缺失或不大
/// 于本地输出预算（8192）的条目让**整次拉取失败**保留旧快照——跳过坏行
/// 再发布会拿半份目录覆盖可用旧目录。档位忠实发布 effort_options（去重；
/// `default` 不发布＝未选择的既有语义；forced_on 模型服务端不接受关闭、
/// 不发布 `off`，2026-12-05 实测 M4/M3.1-Flash 均 forced_on）。
fn parse_config_catalog(value: &Value) -> Result<Vec<WebModel>> {
    // 窗口下限按运行时预算公式倒推（r1 评审 P2-1）：max_input =
    // context_length - max_tokens(8192) - 预留(512)，低于 8705 的条目发布
    // 后输入预算为零/为负，视为异常条目。
    const MIN_CONTEXT: usize = 8_192 + 512 + 1;
    // 业务码门（r1 评审 P2-1）：两处已知信封字段**都**检查（不互斥遮蔽）；
    // 显式非零/非 "0" 字符串/未知类型一律失败（fail-closed），null 视为未填。
    for path in ["/base_resp/status_code", "/statusInfo/code"] {
        let Some(code) = value.pointer(path) else {
            continue;
        };
        if code.is_null() {
            continue;
        }
        let code_value = code.as_i64().or_else(|| {
            code.as_str()
                .and_then(|text| text.trim().parse::<i64>().ok())
        });
        match code_value {
            Some(0) => {}
            Some(_) => {
                return Err(LlmError::BadResponse(
                    "MiniMax 模型列表接口返回业务错误".to_string(),
                ));
            }
            None => {
                return Err(LlmError::BadResponse(
                    "MiniMax 模型列表接口业务码类型异常".to_string(),
                ));
            }
        }
    }
    let models = value
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| LlmError::BadResponse("MiniMax 模型列表缺少 models 数组".to_string()))?;
    let mut out = Vec::new();
    for meta in models {
        let id = meta
            .get("model_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                LlmError::BadResponse("MiniMax 模型列表条目缺少 model_id".to_string())
            })?;
        let context_limit = meta
            .get("context_limit")
            .and_then(Value::as_u64)
            .and_then(|limit| usize::try_from(limit).ok())
            .filter(|limit| *limit >= MIN_CONTEXT)
            .ok_or_else(|| {
                LlmError::BadResponse(format!("MiniMax 模型 {id} 的 context_limit 异常"))
            })?;
        let label = meta
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or(id);
        // 响应无 modalities 字段且附件通道首版未开放（chat 侧一律拒绝）：
        // 不发布未经证实的能力。
        let forced_on = meta
            .pointer("/thinking_config/mode")
            .and_then(Value::as_str)
            == Some("forced_on");
        let mut efforts: Vec<String> = Vec::new();
        for value in meta
            .get("effort_options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            // `default` 不发布＝未选择的既有语义；forced_on 不发布 `off`。
            let Some(level) = value.as_str().filter(|value| {
                matches!(*value, "off" | "low" | "medium" | "high" | "xhigh" | "max")
            }) else {
                continue;
            };
            if forced_on && level == "off" {
                continue;
            }
            if !efforts.iter().any(|published| published == level) {
                efforts.push(level.to_string());
            }
        }
        out.push(WebModel {
            vendor_model: id.to_string(),
            canonical: canonical_id(WebVendor::Minimax, id),
            label: format!("MiniMax · {label}"),
            vision: false,
            files: false,
            thinking_levels: efforts,
            default_thinking: None,
            web_search: false,
            // 官网聊天请求体直发条目声明的 context_limit（M4=400000、
            // M3.1-Flash=512000，2026-12-05 实测）；聊天 body 直接用本值。
            context_length: context_limit,
            max_tokens: 8_192,
        });
    }
    // 同 id 跨条目重复按首现保留（MiMo 轮教训：不能假设目录条目唯一）。
    {
        let mut seen = std::collections::BTreeSet::new();
        out.retain(|model| seen.insert(model.vendor_model.clone()));
    }
    if out.is_empty() {
        return Err(LlmError::BadResponse("MiniMax 模型列表为空".to_string()));
    }
    Ok(out)
}

/// 身份响应里的游客标记层：根/身份层 + 两个账号对象（`userInfo` 驼峰为 CN 站
/// 实锤形状，`userinfo` 兼容旧记录；2026-12-05 重放实锤，旧注释的小写笔误已纠）。
fn guest_layers(identity: &Value) -> Vec<(&'static str, &Value)> {
    let mut layers = vec![("identity", identity)];
    for key in ["userInfo", "userinfo"] {
        if let Some(info) = identity
            .get(key)
            .filter(|info| info.as_object().is_some_and(|map| !map.is_empty()))
        {
            layers.push(("userinfo", info));
        }
    }
    layers
}

/// 服务端账号证据（r2 P0-03 / r3 P0 / r1-P1、r2-P2 评审收紧）：身份接口 200 +
/// 非业务错误之外，还要有**正面**账号字段——顶层 realUserID / id 类键（值须
/// 形态合法），或账号对象内的**有效值**账号字段。**游客标记优先于一切账号
/// 字段**：根层与账号对象任一显式 `isGuest:true` 即判负；矛盾（Err）也判负。
/// 空对象、只有标记的对象（`{"isGuest":false}`）、只有无效值键（`realUserID:
/// "0"` / `nickname:null`，r2-P2）都不算证据——判定不了的形状 fail-closed。
fn account_evidence(identity: &Value) -> bool {
    match super::merge_guest_flags(&guest_layers(identity)) {
        // 任一层显式游客（含嵌套对象内，r1-P1）→ 不是已登录。
        Ok(Some(true)) => return false,
        // 层间矛盾（一处 true 一处 false）判定不了 → fail-closed。
        Err(_) => return false,
        _ => {}
    }
    if verified_real_user_id(identity).is_some() || super::has_account_identity(identity) {
        return true;
    }
    // 嵌套账号对象须有**有效值**的账号字段（r2-P2：键名存在不等于证据）。
    ["userInfo", "userinfo"].iter().any(|key| {
        identity
            .get(*key)
            .filter(|info| info.as_object().is_some_and(|map| !map.is_empty()))
            .is_some_and(|info| {
                super::has_account_identity(info)
                    || real_user_id_value(info.get("realUserID")).is_some()
            })
    })
}

pub async fn verify(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<bool> {
    // 登录有效性必须由同站身份接口给出正面证据（P0-03）：200 + 非业务错误
    // + 非游客由 fetch_identity/checked_identity 把关，这里只认证据键；
    // 凭据里的 real_user_id 单独不构成登录有效的证据。
    let Some(identity) = fetch_identity(credential, cancel).await? else {
        return Ok(false);
    };
    // 显式游客已在 checked_identity 单次合并判定（None → 未登录，可清除）；
    // 矛盾/类型错误也已在其内部上抛。这里只认正面账号证据（r3-P2）。
    // 候选 ID 互相矛盾与登录门同判（r4-P2）：BadResponse 保留凭据、只记本次
    // 核实失败，绝不能因为第一处有效就当已登录。
    if real_user_id_conflict(&identity) {
        return Err(LlmError::BadResponse(
            "MiniMax 身份响应的两处 realUserID 互相矛盾".to_string(),
        ));
    }
    if account_evidence(&identity) {
        return Ok(true);
    }
    Err(LlmError::BadResponse(
        "MiniMax 身份校验响应缺少账号信息".to_string(),
    ))
}

pub(super) async fn verify_for_login(
    credential: &mut WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<bool> {
    // 登录页 localStorage（user_detail_agent）带出的 realUserID 只是候选
    // 字段（P0-03）：登录有效性必须由同站身份接口的 200 + 非游客 + 账号
    // 证据背书。CN 站账号信息在 data.userInfo（驼峰，2026-12-05 重放实锤），
    // 服务端 realUserID 优先入库；页面带出的 ID 在服务端证据成立时补位。
    let stored = credential
        .fields
        .get("real_user_id")
        .filter(|id| super::valid_real_user_id(id))
        .cloned();
    let identity = match fetch_identity(credential, cancel).await {
        Ok(Some(identity)) => identity,
        // 401/游客：页面材料可能尚未写完（token 刚写入、账号信息未落），
        // 按未就绪继续有界轮询（P1-06：Err 会让安卓侧把登录窗直接关掉）。
        Ok(None) => return Ok(false),
        // 瞬时请求失败（HTTP/网络层）：同样按未就绪重试。
        Err(LlmError::BadStatus { .. })
        | Err(LlmError::Transport { .. })
        | Err(LlmError::Http(_)) => return Ok(false),
        // 业务错误/结构异常（永久性）：交上层提示，不再空转。
        Err(error) => return Err(error),
    };
    // 账号证据（含嵌套对象内的游客标记，r1-P1）先行：游客/无证据一律未就绪，
    // 绝不能因为找到嵌套 realUserID 就跳过游客判定直接入库。
    // 两处 realUserID（CN 驼峰与国际站顶层）同时有效且指向不同账号 → 结构
    // 异常（r2-P2）：拒绝入库并交上层提示，不猜哪个可信。
    if real_user_id_conflict(&identity) {
        return Err(LlmError::BadResponse(
            "MiniMax 身份响应的两处 realUserID 互相矛盾".to_string(),
        ));
    }
    if !account_evidence(&identity) {
        return Ok(false);
    }
    if publish_real_user_id(credential, stored.as_deref(), &identity) {
        return Ok(true);
    }
    Ok(false)
}

/// 身份证据成立后的 ID 入库判定（r13-P1 抽出）：服务端 realUserID 优先；
/// 页面候选回退必须过**发送判据**（sendable_real_user_id，u64 可解析）——
/// 入库即发布为「可发送」的登录态，20 位超 u64 的候选从这条路入库只会造出
/// 「登录成功却无法发送」的凭据。返回是否已就绪（true = 带上了可发送 ID）。
fn publish_real_user_id(
    credential: &mut WebCredential,
    stored: Option<&str>,
    identity: &Value,
) -> bool {
    if let Some(real_user_id) = verified_real_user_id(identity) {
        credential
            .fields
            .insert("real_user_id".to_string(), real_user_id);
        return true;
    }
    match stored {
        Some(real_user_id) if sendable_real_user_id(real_user_id) => {
            credential
                .fields
                .insert("real_user_id".to_string(), real_user_id.to_string());
            true
        }
        // CN 已确认账号但页面 ID 尚未写入/不可发送（超 u64 等）：not ready，
        // 等下一轮材料。
        _ => false,
    }
}

fn real_user_id_value(node: Option<&Value>) -> Option<String> {
    match node? {
        Value::String(value)
            if value.parse::<u64>().ok().is_some_and(|id| id > 0)
                && value.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            Some(value.clone())
        }
        Value::Number(value) => value.as_u64().filter(|id| *id > 0).map(|id| id.to_string()),
        _ => None,
    }
}

/// 两处服务端 realUserID 是否同时有效且互不相同（r2-P2）。
/// 服务端 realUserID 的已知位置（r3-P2 共用一份）：CN 驼峰对象、旧小写对象、
/// 国际站顶层。证据、冲突检查与入库读取都必须走同一份列表，避免「证据认了
/// 小写对象、保存却回退页面缓存」的错位。
fn real_user_id_candidates(identity: &Value) -> Vec<Option<&Value>> {
    vec![
        identity
            .get("userInfo")
            .and_then(|info| info.get("realUserID")),
        identity
            .get("userinfo")
            .and_then(|info| info.get("realUserID")),
        identity.get("realUserID"),
    ]
}

fn real_user_id_conflict(identity: &Value) -> bool {
    let values: Vec<String> = real_user_id_candidates(identity)
        .into_iter()
        .filter_map(real_user_id_value)
        .collect();
    values
        .iter()
        .any(|value| values.iter().any(|other| other != value))
}

fn verified_real_user_id(identity: &Value) -> Option<String> {
    // CN 站 realUserID 在 data.userInfo（驼峰，2026-12-05 重放实锤）；
    // 协议文档的顶层形状适用于国际站。同时有效且冲突由
    // real_user_id_conflict 在入库前拦截，这里按位置优先级返回第一个。
    real_user_id_candidates(identity)
        .into_iter()
        .filter_map(real_user_id_value)
        .next()
}

async fn fetch_identity(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Option<Value>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    // 身份端点支持在尚未取得 realUserID 时进行同站请求。
    let response = signed_get(&client, credential, "0", "/v1/api/user/info")?
        .send_with_cancel(cancel)
        .await?;
    let status = response.status();
    if status.as_u16() == 401 {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(LlmError::BadStatus {
            status: status.as_u16(),
            body: "upstream_error".to_string(),
        });
    }
    let body = sse::read_body_strict(response, "MiniMax", 64 * 1024).await?;
    let value = serde_json::from_str::<Value>(&body)
        .map_err(|_| LlmError::BadResponse("MiniMax 身份校验响应不可解析".to_string()))?;
    checked_identity(value)
}

fn checked_identity(mut value: Value) -> Result<Option<Value>> {
    let identity = value.get("data").unwrap_or(&value);
    if [&value, identity]
        .into_iter()
        .any(|profile| profile.get("error").is_some_and(|error| !error.is_null()))
        || ["/base_resp/status_code", "/statusInfo/code"]
            .into_iter()
            .filter_map(|path| value.pointer(path))
            .any(|code| code.as_i64() != Some(0) && code.as_str() != Some("0"))
    {
        return Err(LlmError::BadResponse(
            "MiniMax 身份接口返回业务错误".to_string(),
        ));
    }
    // 单次合并全部游客标记层（r3-P2）：根、data 与两个账号对象拼写——此前
    // checked/verify 分两次合并会丢失跨层矛盾（root:false + data.userInfo:true
    // 曾被并成「游客」清掉凭据；data:true 则提前返回、跳过嵌套 false/非法值）。
    // 一致的显式游客 → None（未登录，可清除）；类型错误/矛盾 → BadResponse。
    let mut layers: Vec<(&str, &Value)> = vec![("root", &value), ("identity", identity)];
    for key in ["userInfo", "userinfo"] {
        if let Some(info) = identity
            .get(key)
            .filter(|info| info.as_object().is_some_and(|map| !map.is_empty()))
        {
            layers.push(("userinfo", info));
        }
    }
    if super::merge_guest_flags(&layers)? == Some(true) {
        return Ok(None);
    }
    Ok(Some(
        value.get_mut("data").map(Value::take).unwrap_or(value),
    ))
}

fn signed_get(
    client: &reqwest::Client,
    credential: &WebCredential,
    real_user_id: &str,
    path: &str,
) -> Result<reqwest::RequestBuilder> {
    let endpoints = endpoints(credential)?;
    let api = endpoints.api;
    let token = credential.require("token", "token")?;
    let print = fingerprint(token, real_user_id, endpoints.region);
    let query = util::query_string(&print.wire);
    let signed_query = util::query_string(&print.signed);
    let ts_s = print.unix_ms / 1000;
    let x_signature = util::md5_hex(format!("{ts_s}{SALT}").as_bytes());
    let yy = util::md5_hex(
        format!(
            "{}_{}{}ooui",
            util::encode_uri_component(&format!("{path}?{signed_query}")),
            "{}",
            util::md5_hex(print.unix_ms.to_string().as_bytes())
        )
        .as_bytes(),
    );
    Ok(client
        .get(format!("{api}{path}?{query}"))
        .headers(util::header_map(&[
            ("accept", "application/json, */*"),
            ("content-type", "application/json"),
            ("origin", api),
            ("referer", &format!("{api}/")),
            ("user-agent", UA),
            ("token", token),
            ("x-timestamp", &ts_s.to_string()),
            ("x-signature", &x_signature),
            ("yy", &yy),
        ])))
}

#[allow(dead_code)]
fn unused(_: &[u8]) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn noops() -> (OnText, OnReasoning) {
        (Arc::new(|_: &str| {}), Arc::new(|_: &str| {}))
    }

    /// 构建 WebReply（测试辅助）：先取 end 再移动其余字段。
    fn build_reply(state: StreamState) -> WebReply {
        let end = end_state(&state);
        WebReply {
            text: state.text,
            reasoning: state.reasoning,
            usage: None,
            end,
            vendor_stop: state.vendor_stop,
            error: state.error,
            vendor_code: None,
        }
    }

    /// 带捕获的回调：返回（正文暂存, OnText, 思考暂存, OnReasoning）。
    fn sinks() -> (
        Arc<std::sync::Mutex<String>>,
        OnText,
        Arc<std::sync::Mutex<String>>,
        OnReasoning,
    ) {
        let text = Arc::new(std::sync::Mutex::new(String::new()));
        let reasoning = Arc::new(std::sync::Mutex::new(String::new()));
        let on_text: OnText = {
            let sink = text.clone();
            Arc::new(move |delta: &str| sink.lock().unwrap().push_str(delta))
        };
        let on_reasoning: OnReasoning = {
            let sink = reasoning.clone();
            Arc::new(move |delta: &str| sink.lock().unwrap().push_str(delta))
        };
        (text, on_text, reasoning, on_reasoning)
    }

    #[test]
    fn publish_real_user_id_gates_page_candidate_on_sendable() {
        // r13-P1 回归：登录回退发布点与发送侧同口径——20 位超 u64 的页面候选
        // 在发送侧永远 MaterialIncomplete，不得经回退入库成「登录成功」。
        let credential_with = |stored: Option<&str>| {
            let mut fields = std::collections::BTreeMap::new();
            fields.insert("token".to_string(), "t".to_string());
            if let Some(id) = stored {
                fields.insert("real_user_id".to_string(), id.to_string());
            }
            WebCredential::new(WebVendor::Minimax, fields)
        };
        // 无 realUserID 的身份证据（只有 id 字段）+ 20 位超 u64 页面候选 →
        // 不得发布（r13-P1 场景）。
        let mut credential = credential_with(Some("18446744073709551616"));
        let identity = json!({"userInfo": {"id": 42, "isGuest": false}});
        assert!(!publish_real_user_id(
            &mut credential,
            Some("18446744073709551616"),
            &identity
        ));
        assert_eq!(credential.get("real_user_id"), Some("18446744073709551616"));
        // 同形状 + 短 ID（可发送口径）→ 发布。
        let mut credential = credential_with(Some("123"));
        assert!(publish_real_user_id(
            &mut credential,
            Some("123"),
            &identity
        ));
        assert_eq!(credential.get("real_user_id"), Some("123"));
        // 服务端 realUserID 优先（不受候选影响）。
        let mut credential = credential_with(Some("123"));
        let server = json!({"userInfo": {"realUserID": "585231085353607177", "isGuest": false}});
        assert!(publish_real_user_id(&mut credential, Some("123"), &server));
        assert_eq!(credential.get("real_user_id"), Some("585231085353607177"));
        // 无候选无服务端 ID → 未就绪。
        let mut credential = credential_with(None);
        assert!(!publish_real_user_id(&mut credential, None, &identity));
    }

    #[test]
    fn chat_real_user_id_matches_identity_ingestion_criterion() {
        // r12-P1：登录入库（real_user_id_value：非零纯数字、可解析 u64）接受
        // 的 ID，聊天/目录发送必须同样接受——「短 ID 登录成功、发送被拒」的
        // 契约分裂会让同一次登录白发。
        let credential = |id: Option<&str>| {
            let mut fields = std::collections::BTreeMap::new();
            fields.insert("token".to_string(), "t".to_string());
            if let Some(id) = id {
                fields.insert("real_user_id".to_string(), id.to_string());
            }
            WebCredential::new(WebVendor::Minimax, fields)
        };
        // 短 ID（身份侧可入库）必须放行。
        assert!(chat_real_user_id(&credential(Some("123"))).is_ok());
        // 18 位 CN 实测形状放行。
        assert!(chat_real_user_id(&credential(Some("585231085353607177"))).is_ok());
        // 缺失 / "0" / 非数字 / 溢出 u64 一律 MaterialIncomplete。
        assert!(matches!(
            chat_real_user_id(&credential(None)),
            Err(LlmError::Web {
                kind: WebErrorKind::MaterialIncomplete,
                ..
            })
        ));
        for bad in ["0", "", "abc", "12a", "01234567890123456789012345"] {
            assert!(
                matches!(
                    chat_real_user_id(&credential(Some(bad))),
                    Err(LlmError::Web {
                        kind: WebErrorKind::MaterialIncomplete,
                        ..
                    })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn device_id_is_numeric_only_and_stable_per_account() {
        // 2026-12-05 真机 401 定案：message 端点只接受纯数字 device_id（官网
        // tab_device_id 语义）；`17`+hex 字母数字混排被拒 401，且 identity 端
        // 点不验该格式（登录校验一直过的原因）。回归：格式纯数字 + 按账号稳定。
        let device_id = |uid: &str| {
            fingerprint("tok", uid, "cn")
                .wire
                .into_iter()
                .find(|(key, _)| key == "device_id")
                .map(|(_, value)| value)
                .unwrap()
        };
        let a = device_id("585231085353607177");
        assert!(!a.is_empty() && a != "0");
        assert!(a.bytes().all(|byte| byte.is_ascii_digit()), "{a}");
        // r11-P2：直接钉死长度——官网 tab_device_id 语义（8 位），1 位或 19 位
        // 都进过 401。
        assert_eq!(a.len(), 8, "{a}");
        assert_eq!(a, device_id("585231085353607177"), "同账号应稳定");
        assert_ne!(a, device_id("585231085353607178"), "不同账号应不同");
        // 未取得 realUserID（登录校验路径）保持 "0"。
        assert_eq!(device_id("0"), "0");
    }

    #[test]
    fn account_evidence_rejects_empty_and_guest_shapes() {
        // r3 P0：空对象/空 userinfo/userinfo 内嵌游客标记都不构成账号证据；
        // 判定不了的形状 fail-closed。r1-P1：嵌套对象内的显式游客标记优先于
        // 一切账号字段；标记矛盾判负。
        for identity in [
            json!({}),
            json!({"data": {}}),
            json!({"userInfo": {}}),
            json!({"userInfo": {"isGuest": true}}),
            json!({"userinfo": {}}),
            json!({"userinfo": {"isGuest": true}}),
            json!({"id": 42, "isGuest": true}),
            // r1-P1 回归：嵌套 realUserID + 同对象显式游客 → 游客优先。
            json!({"userInfo": {"realUserID": "123456789012345678", "isGuest": true}}),
            // 只有标记的对象（显式非游客）没有实质资料，不算证据。
            json!({"userInfo": {"isGuest": false}}),
            json!({"userinfo": {"isGuest": false}}),
            // 嵌套对象只有 null 标记（类型未知）→ merge_guest_flags 报结构错误
            // → account_evidence 判负（fail-closed）。
            json!({"userinfo": {"isGuest": null, "nickname": "用户"}}),
            // 两种拼写同现且标记矛盾 → fail-closed。
            json!({
                "userInfo": {"realUserID": "123456789012345678", "isGuest": false},
                "userinfo": {"isGuest": true}
            }),
        ] {
            assert!(!account_evidence(&identity), "{identity}");
        }
        assert!(account_evidence(
            &json!({"realUserID": "123456789012345678"})
        ));
        // CN 站实锤形状（2026-12-05 重放）：账号在 data.userInfo（驼峰）。
        let cn = json!({
            "userInfo": {
                "userID": "PQnygdvjBZne",
                "realUserID": "585231085353607177",
                "name": "MiniMax336934",
                "phone": "13800000000"
            },
            "relation": 0
        });
        assert!(account_evidence(&cn));
        assert_eq!(
            verified_real_user_id(&cn).as_deref(),
            Some("585231085353607177")
        );
        // 同对象显式非游客标记 + 嵌套 realUserID：证据成立（r1-P1 正向）。
        assert!(account_evidence(&json!({
            "userInfo": {"realUserID": "123456789012345678", "isGuest": false}
        })));
        // r2-P2：键名存在不等于证据——值须形态合法（realUserID 无效值、
        // nickname 为 null 都判负）。
        assert!(!account_evidence(&json!({
            "userInfo": {"isGuest": false, "realUserID": "0"}
        })));
        assert!(!account_evidence(&json!({"userinfo": {"nickname": null}})));
        // r2-P2 语义收紧（值校验，fail-closed）：旧形状假设「nickname 即证据」
        // 作废——未被 has_account_identity 认可的键值不算账号字段。
        assert!(!account_evidence(
            &json!({"userinfo": {"nickname": "用户"}})
        ));
        assert!(!account_evidence(&json!({
            "userinfo": {"nickname": "用户", "guest": false}
        })));
        // 有效值账号字段仍然成立（has_account_identity 认 id 类/email/phone）。
        assert!(account_evidence(
            &json!({"userinfo": {"phone": "13800000000"}})
        ));
    }

    #[test]
    fn conflicting_real_user_ids_are_rejected() {
        // r2-P2：两处 realUserID 同时有效且不同 → 结构冲突。
        assert!(real_user_id_conflict(&json!({
            "userInfo": {"realUserID": "123456789012345678"},
            "realUserID": "923456789012345678"
        })));
        // 同值/单处/无效值都不算冲突。
        assert!(!real_user_id_conflict(&json!({
            "userInfo": {"realUserID": "123456789012345678"},
            "realUserID": "123456789012345678"
        })));
        assert!(!real_user_id_conflict(
            &json!({"userInfo": {"realUserID": "123456789012345678"}})
        ));
        assert!(!real_user_id_conflict(&json!({"realUserID": "0"})));
        // 冲突时 verified_real_user_id 返回第一处，入库由调用方的 conflict 门拦。
        assert_eq!(
            verified_real_user_id(&json!({
                "userInfo": {"realUserID": "123456789012345678"},
                "realUserID": "923456789012345678"
            }))
            .as_deref(),
            Some("123456789012345678")
        );
    }

    #[test]
    fn routes_minimax_requests_by_credential_origin() {
        let mut credential = WebCredential::new(WebVendor::Minimax, Default::default());
        let global = endpoints(&credential).unwrap();
        assert_eq!(global.api, super::super::super::MINIMAX_GLOBAL_ORIGIN);
        assert_eq!(global.stream, "https://agent-stream.minimax.io");
        assert_eq!(global.region, "en");

        credential
            .fields
            .insert("login_origin".into(), MINIMAX_CHINA_ORIGIN.into());
        let china = endpoints(&credential).unwrap();
        assert_eq!(china.api, MINIMAX_CHINA_ORIGIN);
        assert_eq!(china.stream, "https://agent-stream.minimax.cn");
        let print = fingerprint("test-token", "test-id", china.region);
        let china_region = ("region".to_string(), "cn".to_string());
        assert!(print.wire.contains(&china_region));
        assert!(print.signed.contains(&china_region));

        credential
            .fields
            .insert("login_origin".into(), "https://account.minimax.cn".into());
        assert!(endpoints(&credential).is_err());
    }

    #[test]
    fn preserves_large_account_ids_from_minimax_identity_response() {
        for identity in [
            json!({"realUserID": "123456789012345678"}),
            json!({"realUserID": 123456789012345678u64}),
        ] {
            assert_eq!(
                verified_real_user_id(&identity).as_deref(),
                Some("123456789012345678")
            );
        }
        assert!(verified_real_user_id(&json!({"userID": "unrelated"})).is_none());
    }

    #[test]
    fn minimax_identity_rejects_error_envelopes_with_an_account_id() {
        for error in [
            json!({"error":{"code":"unauthorized"},"data":{"realUserID":"123"}}),
            json!({"base_resp":{"status_code":1022100011},"data":{"realUserID":"123"}}),
            json!({"statusInfo":{"code":"1022100011"},"data":{"realUserID":"123"}}),
        ] {
            assert!(checked_identity(error).is_err());
        }
        let identity =
            checked_identity(json!({"statusInfo":{"code":0},"data":{"realUserID":"123"}}))
                .unwrap()
                .unwrap();
        assert_eq!(verified_real_user_id(&identity).as_deref(), Some("123"));
    }

    #[test]
    fn china_identity_request_uses_bootstrap_account_on_same_site() {
        let credential = WebCredential::new(
            WebVendor::Minimax,
            [
                ("login_origin".into(), MINIMAX_CHINA_ORIGIN.into()),
                ("token".into(), "test-token".into()),
            ]
            .into_iter()
            .collect(),
        );
        let request = signed_get(
            &reqwest::Client::new(),
            &credential,
            "0",
            "/v1/api/user/info",
        )
        .unwrap()
        .build()
        .unwrap();
        assert_eq!(request.url().host_str(), Some("agent.minimax.cn"));
        assert_eq!(request.url().path(), "/v1/api/user/info");
        assert!(request
            .url()
            .query_pairs()
            .any(|(k, v)| k == "user_id" && v == "0"));
        assert!(request
            .url()
            .query_pairs()
            .any(|(k, v)| k == "region" && v == "cn"));
        assert!(request.headers().contains_key("x-signature"));
    }

    #[test]
    fn done_marker_alone_is_transport_close() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        let control = handle_data(&mut state, "[DONE]", &on_text, &on_reasoning).unwrap();
        assert!(matches!(control, Control::Stop));
        assert_eq!(end_state(&state), StreamEnd::TransportClosed);
    }

    #[test]
    fn chunk_finish_completes() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"hi","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(end_state(&state), StreamEnd::Completed);
    }

    #[test]
    fn thinking_only_stream_delivers_closing_aggregation() {
        // 2026-12-08 真机回归：type=6 只流 thinking_content（finish 收尾），
        // 答案整体在 closing type=2。finalize_on_success 在成功归约后兜底
        // 交付；成功仍由 finish=true 驱动。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for chunk in [
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","thinking_content":"想一想","msg_content":"","finish":false}}"#,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
        ] {
            handle_data(&mut state, chunk, &on_text, &on_reasoning).unwrap();
        }
        // 聚合帧快照留到终态；重述 thinking 不叠加（增量思考已交付）。
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"assistant","thinking_content":"想一想（重述）","msg_content":"最终答案"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(end_state(&state), StreamEnd::Completed);
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert_eq!(state.text, "最终答案");
        assert_eq!(*text_sink.lock().unwrap(), "最终答案");
        assert_eq!(*reasoning_sink.lock().unwrap(), "想一想");
    }

    #[test]
    fn aggregation_not_duplicated_after_text_chunks() {
        // 协议 §7.4 防重复：正文增量已交付后，closing type=2 的重述全文
        // 在终态不再参与交付。
        let mut state = StreamState::default();
        let (text_sink, on_text, _reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"增量答案","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"assistant","msg_content":"增量答案（重述全文）"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(end_state(&state), StreamEnd::Completed);
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert_eq!(state.text, "增量答案");
        assert_eq!(*text_sink.lock().unwrap(), "增量答案");
    }

    #[test]
    fn user_echo_aggregation_is_not_completion() {
        // §7.4 回声帧（type=2 role=user）：既不交付也不当完成信号。
        let mut state = StreamState::default();
        let (text_sink, on_text, _reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"user","msg_content":"我自己发出的话"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(end_state(&state), StreamEnd::TransportClosed);
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert!(state.text.is_empty());
        assert_eq!(*text_sink.lock().unwrap(), "");
    }

    #[test]
    fn invalid_aggregation_frames_never_complete_half_text() {
        // r1-P0-2：显式 null / 空对象 / 未知角色的聚合帧既不交付也不当完成
        // 信号——已有正文增量（finish=false）不得被放行成 Completed 落库。
        let mut state = StreamState::default();
        let (text_sink, on_text, _reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"半截正文","finish":false}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for frame in [
            r#"{"type":2,"agent_message":null}"#,
            r#"{"type":2,"agent_message":{}}"#,
            r#"{"type":2,"agent_message":{"role":"tool","msg_content":"工具消息"}}"#,
        ] {
            handle_data(&mut state, frame, &on_text, &on_reasoning).unwrap();
        }
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert_eq!(end_state(&state), StreamEnd::TransportClosed);
        assert_eq!(state.text, "半截正文");
        assert_eq!(*text_sink.lock().unwrap(), "半截正文");
    }

    #[test]
    fn duplicate_aggregations_deliver_once() {
        // r1-P1-1/r2-P1-1：重复聚合帧只保留首份快照；成功归约（合法 finish）
        // 后 finalize 至多交付一次。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for frame in [
            r#"{"type":2,"agent_message":{"role":"assistant","msg_content":"答案","thinking_content":"思路"}}"#,
            r#"{"type":2,"agent_message":{"role":"assistant","msg_content":"答案","thinking_content":"思路"}}"#,
        ] {
            handle_data(&mut state, frame, &on_text, &on_reasoning).unwrap();
        }
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert_eq!(state.text, "答案");
        assert_eq!(*text_sink.lock().unwrap(), "答案");
        assert_eq!(*reasoning_sink.lock().unwrap(), "思路");
    }

    #[test]
    fn whitespace_chunks_keep_aggregation_fallback() {
        // r1-P1-1：纯空白正文增量不算「已交付正文」，不关聚合兜底。
        let mut state = StreamState::default();
        let (text_sink, on_text, _reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":" ","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"assistant","msg_content":"聚合答案"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(end_state(&state), StreamEnd::Completed);
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert_eq!(state.text, " 聚合答案");
        assert!(!state.text.trim().is_empty());
        assert_eq!(text_sink.lock().unwrap().trim(), "聚合答案");
    }

    #[test]
    fn early_aggregation_with_later_text_chunks_no_double() {
        // r1-P1-1：type=2 早到只存快照，后续正文增量照常交付；finalize 见
        // text_chunked=true 不再补发全文。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"assistant","msg_content":"重述全文","thinking_content":"聚合思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"增量","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(end_state(&state), StreamEnd::Completed);
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert_eq!(state.text, "增量");
        assert_eq!(*text_sink.lock().unwrap(), "增量");
        // 正文增量缺席思考时，聚合帧独有的思考在终态兜底交付。
        assert_eq!(*reasoning_sink.lock().unwrap(), "聚合思考");
        assert!(state.reasoning.is_some());
    }

    #[test]
    fn non_assistant_finish_never_completes_with_aggregation() {
        // r2-P0-1：tool / 缺角色 / 非字符串角色的 finish 不是厂商明确完成，
        // 随后的合法聚合正文不得把它们救成成功答复（归约 StreamAborted）。
        let chunks = [
            r#"{"type":6,"agent_message_chunk":{"role":"tool","finish":true}}"#,
            r#"{"type":6,"agent_message_chunk":{"finish":true}}"#,
            r#"{"type":6,"agent_message_chunk":{"role":123,"finish":true}}"#,
        ];
        for chunk in chunks {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            handle_data(&mut state, chunk, &on_text, &on_reasoning).unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"agent_message":{"role":"assistant","msg_content":"聚合答案"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = WebReply {
                text: state.text.clone(),
                reasoning: state.reasoning.clone(),
                usage: None,
                end: end_state(&state),
                vendor_stop: state.vendor_stop.clone(),
                error: state.error,
                vendor_code: None,
            };
            assert!(
                matches!(
                    reply.into_outcome(WebVendor::Minimax),
                    Err(LlmError::StreamAborted(_))
                ),
                "非 assistant finish 不得完成"
            );
            assert_eq!(*text_sink.lock().unwrap(), "");
            assert_eq!(*reasoning_sink.lock().unwrap(), "");
        }
    }

    #[test]
    fn assistant_finish_with_aggregation_text_completes() {
        // r2-P0-1 正向：无正文的合法 assistant finish + 合法聚合帧 → 成功。
        let mut state = StreamState::default();
        let (text_sink, on_text, _reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"assistant","msg_content":"聚合答案"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = WebReply {
            text: state.text.clone(),
            reasoning: state.reasoning.clone(),
            usage: None,
            end: end_state(&state),
            vendor_stop: state.vendor_stop.clone(),
            error: state.error,
            vendor_code: None,
        };
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(state.text, "聚合答案");
        assert_eq!(*text_sink.lock().unwrap(), "聚合答案");
    }

    #[test]
    fn aggregation_id_conflict_blocks_fallback() {
        // r2-P0-1：聚合帧 msg_id 与答复流显式冲突 → 不兜底（正文为空报
        // EmptyAnswer，绝不外发他帧内容）。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"别帧正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert_eq!(end_state(&state), StreamEnd::Completed);
        assert!(state.text.is_empty());
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn early_empty_aggregation_frame_does_not_block() {
        // r2-P1-2：全空白聚合帧不入快照，不挡真正的收尾正文。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"assistant","msg_content":"收尾正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert_eq!(state.text, "收尾正文");
        assert_eq!(*text_sink.lock().unwrap(), "收尾正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn early_thinking_only_aggregation_then_content_fills() {
        // r2-P1-2：早到仅思考帧先入快照，后续正文帧填补正文空位（各保留
        // 第一份非空白值），终态各交付一次。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"assistant","thinking_content":"聚合思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"assistant","msg_content":"收尾正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert_eq!(state.text, "收尾正文");
        assert_eq!(*text_sink.lock().unwrap(), "收尾正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "聚合思考");
        assert_eq!(state.reasoning.as_deref(), Some("聚合思考"));
    }

    #[test]
    fn failed_stream_never_emits_aggregation_fallback() {
        // r2-P1-1：缺 finish、仅 length、业务错误三种失败归约都不把聚合
        // 内容送进回调。

        // ① 聚合后无 finish → TransportClosed。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"assistant","msg_content":"全文","thinking_content":"思路"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert_eq!(end_state(&state), StreamEnd::TransportClosed);
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");

        // ② 合法 finish 之后仅剩 length 停止 → 长度错误优先，不外发聚合。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","msg_content":"全文","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = WebReply {
            text: state.text.clone(),
            reasoning: state.reasoning.clone(),
            usage: None,
            end: end_state(&state),
            vendor_stop: state.vendor_stop.clone(),
            error: state.error,
            vendor_code: None,
        };
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(_))
        ));
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");

        // ③ 业务错误与 length 并存 → 业务错误胜出，同样不外发聚合。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"assistant","msg_content":"全文","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":9,"status":3}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = WebReply {
            text: state.text.clone(),
            reasoning: state.reasoning.clone(),
            usage: None,
            end: end_state(&state),
            vendor_stop: state.vendor_stop.clone(),
            error: state.error,
            vendor_code: None,
        };
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::Web {
                kind: WebErrorKind::Forbidden,
                ..
            })
        ));
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn tool_aggregation_length_signal_ignored_after_success() {
        // r2-P2-2：tool 聚合帧的嵌入长度信号不归约（assistant 门），合法
        // 完成不受干扰。
        let mut state = StreamState::default();
        let (text_sink, on_text, _reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"增量答案","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"tool","msg_content":"工具消息","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(state.vendor_stop, None);
        assert_eq!(end_state(&state), StreamEnd::Completed);
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert_eq!(state.text, "增量答案");
        assert_eq!(*text_sink.lock().unwrap(), "增量答案");
    }

    #[test]
    fn assistant_aggregation_length_beats_success() {
        // r2-P2-2：合法 assistant 聚合帧的嵌入截断优先于成功（不落库）。
        let mut state = StreamState::default();
        let (text_sink, on_text, _reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量答案","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","msg_content":"重述全文","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(_))
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量答案");
    }

    #[test]
    fn cross_message_aggregation_after_finish_is_rejected() {
        // r3-P0-1 表序 ①：finish(m1/t1) → 仅思考聚合(缺 msg_id, t1) →
        // 正文聚合(m2/t1)。m2 正文不得落库；匹配思考按 r3-P1-1 不外发
        // （正文仍空 → EmptyAnswer）。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思路"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"别帧正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let end = end_state(&state);
        let reply = WebReply {
            text: state.text,
            reasoning: state.reasoning,
            usage: None,
            end,
            vendor_stop: state.vendor_stop,
            error: state.error,
            vendor_code: None,
        };
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::Web {
                kind: WebErrorKind::EmptyAnswer,
                ..
            })
        ));
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn aggregation_turn_conflict_with_reply_is_rejected() {
        // r3-P0-1 表序 ②：仅思考聚合(m1, 缺 turn_id) → 正文聚合(m1/t2) →
        // finish(m1/t1)。终态 turn 冲突：t2 的正文与整份快照都不外发。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"思路A"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant","msg_content":"他轮正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert_eq!(end_state(&state), StreamEnd::Completed);
        assert!(state.text.is_empty());
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn stale_snapshot_replaced_by_matching_candidate() {
        // r3-P0-1 反向：m2/t1 内容快照先到（答复未锚定）→ finish(m1/t1) →
        // m1/t1 合法正文聚合 → 旧快照让位给匹配候选，正文正常落库。
        let mut state = StreamState::default();
        let (text_sink, on_text, _reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"旧快照正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"合法正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let text = state.text.clone();
        let reasoning = state.reasoning.clone();
        let end = end_state(&state);
        let reply = WebReply {
            text: state.text,
            reasoning: state.reasoning,
            usage: None,
            end,
            vendor_stop: state.vendor_stop,
            error: state.error,
            vendor_code: None,
        };
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(text, "合法正文");
        assert_eq!(*text_sink.lock().unwrap(), "合法正文");
        assert!(reasoning.is_none());
    }

    #[test]
    fn cross_message_finish_never_completes() {
        // r3-P0-1：答复锚定 m1/t1 后，m2 chunk 的 finish 不得完成当前答复；
        // 随后的 m1/t1 聚合正文因流未完成而不外发（StreamAborted）。
        let mut state = StreamState::default();
        let (text_sink, on_text, _reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":""}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m2","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"合法正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let end = end_state(&state);
        let reply = WebReply {
            text: state.text,
            reasoning: state.reasoning,
            usage: None,
            end,
            vendor_stop: state.vendor_stop,
            error: state.error,
            vendor_code: None,
        };
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::StreamAborted(_))
        ));
        assert_eq!(*text_sink.lock().unwrap(), "");
    }

    #[test]
    fn reasoning_only_aggregation_never_emits_callbacks() {
        // r3-P1-1：只有聚合思考、正文仍空的流不外发任何聚合增量——运行时
        // 直接报 EmptyAnswer（思考保留在回复里供归因文案）。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"assistant","thinking_content":"聚合思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let end = end_state(&state);
        let reply = WebReply {
            text: state.text,
            reasoning: state.reasoning,
            usage: None,
            end,
            vendor_stop: state.vendor_stop,
            error: state.error,
            vendor_code: None,
        };
        let error = reply.into_outcome(WebVendor::Minimax).unwrap_err();
        assert!(matches!(
            error,
            LlmError::Web {
                kind: WebErrorKind::EmptyAnswer,
                ..
            }
        ));
        assert!(error.to_string().contains("流中只收到思考过程"));
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn partial_anchor_not_polluted_by_conflicting_frame() {
        // r4-P0-1 表序：m1/— 锚定后，m2/t2 冲突帧不得在缺失维度写入 t2；
        // 后续 t2 正文候选在锚补齐时被淘汰；合法 m1/t1 finish 正常完成。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","agent_message_chunk":{"role":"assistant","msg_content":""}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m2","turn_id":"t2","agent_message_chunk":{"role":"assistant","msg_content":""}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(state.reply_msg_id.as_deref(), Some("m1"));
        assert_eq!(state.reply_turn_id.as_deref(), None);
        handle_data(
            &mut state,
            r#"{"type":2,"turn_id":"t2","agent_message":{"role":"assistant","msg_content":"他轮正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert_eq!(state.reply_msg_id.as_deref(), Some("m1"));
        assert_eq!(state.reply_turn_id.as_deref(), Some("t1"));
        assert!(state.text.is_empty());
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn partial_anchor_symmetric_turn_first() {
        // r4-P0-1 对称：turn 先锚定，冲突帧不得写入缺失的 msg 维度。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":""}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m2","turn_id":"t2","agent_message_chunk":{"role":"assistant","msg_content":""}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(state.reply_msg_id.as_deref(), None);
        assert_eq!(state.reply_turn_id.as_deref(), Some("t1"));
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"他轮正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert_eq!(state.reply_msg_id.as_deref(), Some("m1"));
        assert_eq!(state.reply_turn_id.as_deref(), Some("t1"));
        assert!(state.text.is_empty());
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn legal_content_survives_cross_candidate_conflict() {
        // r4-P1-1 表序 ①：m1 正文候选 → m2 思考候选（显式冲突，另立暂存）→
        // m1/t1 finish 锚定补齐时淘汰 m2 候选，合法正文交付一次。
        let mut state = StreamState::default();
        let (text_sink, on_text, _reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"合法正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"他帧思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let text = state.text.clone();
        let reasoning = state.reasoning.clone();
        let end = end_state(&state);
        let reply = WebReply {
            text,
            reasoning,
            usage: None,
            end,
            vendor_stop: state.vendor_stop,
            error: state.error,
            vendor_code: None,
        };
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(state.text, "合法正文");
        assert_eq!(*text_sink.lock().unwrap(), "合法正文");
        assert!(state.reasoning.is_none());
    }

    #[test]
    fn matching_candidate_after_stale_purge_survives() {
        // r4-P1-1 表序 ②：m2 思考候选 → m1/t1 finish（淘汰 m2 候选）→
        // —/t1 合法正文 → 交付一次，不再继承冲突 ID。
        let mut state = StreamState::default();
        let (text_sink, on_text, _reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"他帧思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"turn_id":"t1","agent_message":{"role":"assistant","msg_content":"合法正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let text = state.text.clone();
        let end = end_state(&state);
        let reply = WebReply {
            text,
            reasoning: state.reasoning.clone(),
            usage: None,
            end,
            vendor_stop: state.vendor_stop,
            error: state.error,
            vendor_code: None,
        };
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "合法正文");
    }

    #[test]
    fn cross_message_length_signal_never_truncates_success() {
        // r4-P1-2：合法 finish 之后，异消息帧（chunk/聚合）的嵌入截断信号
        // 不得把正常完成改判为截断；同源正文正常交付。
        let mut state = StreamState::default();
        let (text_sink, on_text, _reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m2","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"别帧正文","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(state.vendor_stop, None);
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"合法正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let text = state.text.clone();
        let end = end_state(&state);
        let reply = WebReply {
            text,
            reasoning: state.reasoning.clone(),
            usage: None,
            end,
            vendor_stop: state.vendor_stop,
            error: state.error,
            vendor_code: None,
        };
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "合法正文");
    }

    #[test]
    fn overflowed_foreign_candidate_cannot_succeed() {
        // r5-P0-1 表序 1：3 份他轮正文候选占满后，m2/t1 入第 4 份，m1/t1
        // 被超限丢弃；锚定淘汰 3 份他轮候选后，被舍弃候选无法证明与锚冲突
        // → 本地限额，不回调、不成功落库。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for (msg, turn) in [("m3", "t2"), ("m4", "t3"), ("m5", "t4")] {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"{msg}","turn_id":"{turn}","agent_message":{{"role":"assistant","msg_content":"他轮正文-{msg}"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"他消息正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"当前正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message))
                if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn overflowed_matched_content_reports_limit() {
        // r5-P0-1 表序 2：4 份他轮占满，m1/t1 当前正文被超限丢弃；随后合法
        // finish——被舍弃候选（m1/t1）与锚不冲突 → 无法证明安全 → 限额。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for (msg, turn) in [("m3", "t2"), ("m4", "t3"), ("m5", "t4"), ("m6", "t5")] {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"{msg}","turn_id":"{turn}","agent_message":{{"role":"assistant","msg_content":"他轮正文-{msg}"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"当前正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message))
                if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn overflowed_length_signal_cannot_publish_success() {
        // r5-P0-1 表序 3：m1/t1 仅 max_tokens 被超限丢弃后，同源 finish 带
        // 增量正文——被舍弃候选（含停止信号）与锚不冲突 → 限额，截断正文
        // 不得以成功落库。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for (msg, turn) in [("m3", "t2"), ("m4", "t3"), ("m5", "t4"), ("m6", "t5")] {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"{msg}","turn_id":"{turn}","agent_message":{{"role":"assistant","msg_content":"他轮正文-{msg}"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(_))
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn restate_merges_missing_ids_and_is_rejected() {
        // r5-P0-2/r9-P2-1：显式 turn 与缺 turn 的载荷准入时分立（不归并）；
        // —/t1 finish chunk 先锚定 t1，终态才把缺 turn 候选补出 t2 并据此
        // 淘汰；两种帧序都不得成功。
        for swap in [false, true] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            let first = r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"他轮正文"}}"#;
            let second = r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant","msg_content":"他轮正文"}}"#;
            let (a, b) = if swap {
                (second, first)
            } else {
                (first, second)
            };
            handle_data(&mut state, a, &on_text, &on_reasoning).unwrap();
            handle_data(&mut state, b, &on_text, &on_reasoning).unwrap();
            handle_data(
                &mut state,
                r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            assert!(matches!(
                reply.into_outcome(WebVendor::Minimax),
                Err(LlmError::Web {
                    kind: WebErrorKind::EmptyAnswer,
                    ..
                })
            ));
            assert_eq!(*text_sink.lock().unwrap(), "");
            assert_eq!(*reasoning_sink.lock().unwrap(), "");
        }
    }

    #[test]
    fn ambiguous_content_frame_fills_after_purge_both_orders() {
        // r5-P0-2：缺 ID 正文可归到两个互相冲突的思考候选 → 按原 ID 自立；
        // 锚定淘汰他源后按帧序归并，正文与思考各交付一次；两种首帧顺序一致。
        for swap in [false, true] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            let m2 = r#"{"type":2,"msg_id":"m2","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"他源思考"}}"#;
            let m1 = r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"聚合思考"}}"#;
            let (a, b) = if swap { (m1, m2) } else { (m2, m1) };
            handle_data(&mut state, a, &on_text, &on_reasoning).unwrap();
            handle_data(&mut state, b, &on_text, &on_reasoning).unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"turn_id":"t1","agent_message":{"role":"assistant","msg_content":"合法正文"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let text = state.text.clone();
            let reasoning = state.reasoning.clone();
            let reply = WebReply {
                text,
                reasoning,
                usage: None,
                end: end_state(&state),
                vendor_stop: state.vendor_stop,
                error: state.error,
                vendor_code: None,
            };
            assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
            assert_eq!(*text_sink.lock().unwrap(), "合法正文");
            assert_eq!(*reasoning_sink.lock().unwrap(), "聚合思考");
        }
    }

    #[test]
    fn inner_ids_are_read_and_layer_conflicts_reject_frame() {
        // r5-P0-2：type=2 的 ID 在 agent_message 内层（§7.3 形状）——内层
        // m2/t2 与锚 m1/t1 冲突 → 整帧拒收；外层与内层同键冲突也拒收。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"assistant","msg_id":"m2","turn_id":"t2","msg_content":"内层正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m9","turn_id":"t9","agent_message":{"role":"assistant","msg_id":"m1","turn_id":"t1","msg_content":"两层冲突"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        assert!(state.text.is_empty());
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn foreign_length_frame_keeps_own_source() {
        // r5-P1-1：仅带停止原因的异消息帧保留自己的 ID（不并入无 msg 的正文
        // 候选）；锚定后随来源淘汰，合法正文正常交付——锚定前后两种顺序一致。
        for length_first in [true, false] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            let content = r#"{"type":2,"turn_id":"t1","agent_message":{"role":"assistant","msg_content":"合法正文"}}"#;
            let length = r#"{"type":2,"msg_id":"m2","turn_id":"t1","agent_message":{"role":"assistant","finish_reason":"max_tokens"}}"#;
            let (a, b) = if length_first {
                (length, content)
            } else {
                (content, length)
            };
            handle_data(&mut state, a, &on_text, &on_reasoning).unwrap();
            handle_data(&mut state, b, &on_text, &on_reasoning).unwrap();
            handle_data(
                &mut state,
                r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
            assert_eq!(*text_sink.lock().unwrap(), "合法正文");
            assert_eq!(*reasoning_sink.lock().unwrap(), "");
        }
    }

    #[test]
    fn same_source_length_without_finish_still_truncates() {
        // r5-P1-2：同源长度独立帧（合法 finish 缺席、干净 EOF）——归属确认
        // 的嵌套截断仍按 §15.6/§17.5 优先于传输关闭；聚合回调不执行。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(_))
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn evidence_binds_early_snapshot_across_rejected_restate() {
        // r6-P0-1 表序 3：m2/— 他轮正文 → —/t1 finish（锚 turn）→ m2/t2 重述
        // 被锚拒收——被拒帧的来源证据仍把早期快照补上 t2 → 与锚冲突淘汰。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"他轮正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant","msg_content":"他轮正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::Web {
                kind: WebErrorKind::EmptyAnswer,
                ..
            })
        ));
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn evidence_binds_through_anonymous_neighbor() {
        // r6-P0-1 表序 2：匿名思考夹在 m2/— 正文与 m2/t2 重述之间——重述
        // 证据补齐正文快照的 turn（淘汰）；正文仍空 → EmptyAnswer，正文
        // 回调不执行。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"他轮正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"assistant","thinking_content":"匿名思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant","msg_content":"他轮正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::Web {
                kind: WebErrorKind::EmptyAnswer,
                ..
            })
        ));
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn ambiguous_thinking_pairs_do_not_block_same_source_length() {
        // r6-P0-2：chunk m1/— 交付正文并 finish；m1/t1 与 m1/t2 两份思考
        // turn 互斥（歧义）——但 m1/— 的 max_tokens 与锚 msg 显式同源，
        // 长度归约不受歧义丢弃影响 → 截断错误。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant","thinking_content":"思考二"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("长度上限")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn proven_foreign_length_is_ignored() {
        // r6-P0-2 对照：同序但长度帧显式异源（m2）→ 已证明异源，忽略；
        // 歧义思考不外发，chunk 增量正文正常成功。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant","thinking_content":"思考二"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn overflowed_same_source_length_reports_length_error() {
        // r6-P1-1：4 份他轮占满候选 → m1/t1 仅 max_tokens 被超限丢弃（记录
        // 保留停止信号）→ type=6 m1/t1 带增量正文无 finish、干净 EOF——
        // 同源长度照常归约，长度错误优先于传输关闭。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for (msg, turn) in [("m3", "t2"), ("m4", "t3"), ("m5", "t4"), ("m6", "t5")] {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"{msg}","turn_id":"{turn}","agent_message":{{"role":"assistant","msg_content":"他轮正文-{msg}"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("长度上限")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn overflowed_same_source_length_with_finish_reports_length_error() {
        // r6-P1-1（带 finish 分支）：同上但 finish 到达——同源长度仍优先。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for (msg, turn) in [("m3", "t2"), ("m4", "t3"), ("m5", "t4"), ("m6", "t5")] {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"{msg}","turn_id":"{turn}","agent_message":{{"role":"assistant","msg_content":"他轮正文-{msg}"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("长度上限")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn id_only_blank_frame_still_records_evidence() {
        // r7-P0-1：仅 ID / 纯空白的聚合帧在空载荷早退**之前**记录证据——
        // m2/— 他轮正文经该证据补上 t2 后与锚 t1 冲突淘汰，不得交付。
        for payload in [
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant","msg_content":"  ","thinking_content":" "}}"#,
        ] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"他轮正文"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(&mut state, payload, &on_text, &on_reasoning).unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            assert!(matches!(
                reply.into_outcome(WebVendor::Minimax),
                Err(LlmError::Web {
                    kind: WebErrorKind::EmptyAnswer,
                    ..
                })
            ));
            assert_eq!(*text_sink.lock().unwrap(), "");
            assert_eq!(*reasoning_sink.lock().unwrap(), "");
        }
    }

    #[test]
    fn evidence_capacity_exhaustion_blocks_success() {
        // r7-P0-1：证据容量耗尽（第 17 条起无法保存）时，缺 turn 的可交付
        // 候选归属无法确认 → 本地限额，禁止成功落库。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"他轮正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        // 15 帧位于 t9 的他轮正文填满证据（第 2~16 条），重述证据成为
        // 第 17 条 → 容量耗尽。
        for index in 0..15 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"f{index}","turn_id":"t9","agent_message":{{"role":"assistant","msg_content":"他轮正文-{index}"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant","msg_content":"他轮正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn admission_merge_preserves_original_turn() {
        // r7-P0-2/r9-P2-1：准入归并只合并正文/思考、不补维度——缺 turn 的
        // 正文候选终态经 m2 的 t1/t2 矛盾证据判为歧义淘汰；两种末帧顺序一致。
        for swap in [false, true] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"他轮正文"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let restate = r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant","msg_content":"他轮正文"}}"#;
            let thinking = r#"{"type":2,"msg_id":"m2","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"同源思考"}}"#;
            let (a, b) = if swap {
                (thinking, restate)
            } else {
                (restate, thinking)
            };
            handle_data(&mut state, a, &on_text, &on_reasoning).unwrap();
            handle_data(&mut state, b, &on_text, &on_reasoning).unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            assert!(matches!(
                reply.into_outcome(WebVendor::Minimax),
                Err(LlmError::Web {
                    kind: WebErrorKind::EmptyAnswer,
                    ..
                })
            ));
            assert_eq!(*text_sink.lock().unwrap(), "");
            assert_eq!(*reasoning_sink.lock().unwrap(), "");
        }
    }

    #[test]
    fn unknown_reply_msg_makes_length_unexcludable() {
        // r7-P0-3 行 1：chunk —/— 增量正文 finish（锚 msg 未知）→ m1/—
        // 长度信号无法排除属于当前答复 → 流不完整，阻止成功落库。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant","thinking_content":"思考二"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::StreamAborted(message)) if message.contains("响应帧不完整")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn length_frame_before_anchor_still_reports_length() {
        // r7-P0-3 行 2：长度帧先到（证据留存），chunk m1/t1 后锚定——同 msg
        // 信号照常归约报长度错误；两帧交换结果一致。
        for swap in [false, true] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            let length = r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant","finish_reason":"max_tokens"}}"#;
            let chunk = r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#;
            let (a, b) = if swap {
                (chunk, length)
            } else {
                (length, chunk)
            };
            handle_data(&mut state, a, &on_text, &on_reasoning).unwrap();
            handle_data(&mut state, b, &on_text, &on_reasoning).unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            assert!(matches!(
                reply.into_outcome(WebVendor::Minimax),
                Err(LlmError::BadResponse(message)) if message.contains("长度上限")
            ));
            assert_eq!(*text_sink.lock().unwrap(), "增量正文");
            assert_eq!(*reasoning_sink.lock().unwrap(), "");
        }
    }

    #[test]
    fn length_with_turn_anchor_unknown_msg_is_incomplete() {
        // r7-P0-3 行 3：chunk —/t1 空 finish（仅锚 turn）→ 单一 m1/t1 聚合
        // 正文+长度——锚 msg 未知，长度无法排除 → 流不完整（思考回调为空，
        // r9-P2-1）。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"聚合正文","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::StreamAborted(message)) if message.contains("响应帧不完整")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn overflow_recovery_via_evidence_allows_success() {
        // r7-P1-2：4 份他轮占满候选 → m2/— 弃载 → chunk —/t1 增量正文
        // finish → m2/t2 重述被锚拒收（证据留存）——弃载记录经证据补齐 t2
        // 后可证明与锚冲突 → 忽略，合法增量正文成功。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for (msg, turn) in [("m3", "t2"), ("m4", "t3"), ("m5", "t4"), ("m6", "t5")] {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"{msg}","turn_id":"{turn}","agent_message":{{"role":"assistant","msg_content":"他轮正文-{msg}"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"弃载正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant","msg_content":"弃载正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn redundant_aggregation_does_not_trigger_local_limit() {
        // r9-P1-1 行 1：冗余聚合（重复正文）即便证据满也不得把合法增量改判
        // 本地限额——正文已由增量交付，聚合字段不参与补位。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..16 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn first_nonempty_content_wins_over_later_duplicate() {
        // r9-P1-1 行 2：候选按帧序取第一份非空正文，后到重复正文不得覆盖，
        // 证据满也不再误报限额。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"第一份"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","msg_content":"重复"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..15 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "第一份");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn first_nonempty_fields_survive_evidence_full_merge() {
        // r9-P1-1 行 3：正文/思考各取首份非空，冗余聚合思考不改变胜出来源，
        // 证据满仍成功。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"第一份","thinking_content":"首份思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"重复思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..15 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "第一份");
        assert_eq!(*reasoning_sink.lock().unwrap(), "首份思考");
    }

    #[test]
    fn missing_turn_aggregation_thinking_does_not_misreport_limit() {
        // r9-P1-1 行 4：思考已由增量交付时，缺 turn 的冗余聚合思考不补位、
        // 不触发限额。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","thinking_content":"增量思考","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"重复思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..16 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "增量思考");
    }

    #[test]
    fn unique_aggregation_thinking_still_limits_when_evidence_full() {
        // r9-P1-1 失败对照（修复后继续成立）：正文已增量交付、唯一一份聚合
        // 思考会实际补位且其候选缺 turn、证据满 → 本地限额，思考回调为空。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"聚合思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..16 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn unresolved_candidate_conflict_limits_when_evidence_full() {
        // r9-P1-2：第 17 条 m2/t2 证据被弃载后，m2/— 思考候选的 turn 无法补
        // 齐，与 m1/t1 思考候选互斥无法消解，且思考会补位 → 本地限额。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","thinking_content":"思考二"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..14 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn candidate_conflict_resolves_when_turn_evidence_within_capacity() {
        // r9-P1-2 对照：矛盾证据恰在第 16 条保存 → m2 补齐 t2 与锚 t1 冲突
        // 淘汰 → 交付 m1 的思考。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","thinking_content":"思考二"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..13 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "思考一");
    }

    #[test]
    fn explicit_conflict_without_missing_turn_keeps_existing_semantics() {
        // r9-P1-2 对照：两个只靠显式维度必然冲突的候选（turn 已知）维持既有
        // 语义——不交付聚合、不报限额。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考二"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn both_streams_filled_conflict_does_not_limit() {
        // r9-P1-2 对照：两路增量均已填满（正文+思考都交付过），互斥候选无
        // 补位空间 → 不限额，维持成功语义。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","thinking_content":"增量思考","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","thinking_content":"思考二"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..14 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "增量思考");
    }

    #[test]
    fn seventeenth_pending_explicit_length_blocks_even_after_anchor() {
        // r9-P2-1（探针→回归）：17 个显式异源长度撑满待判队列后，后到的锚定
        // 也无法恢复——始终流不完整，阻止成功。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 2..19 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"m{index}","turn_id":"t{index}","agent_message":{{"role":"assistant","finish_reason":"max_tokens"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::StreamAborted(message)) if message.contains("响应帧不完整")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn sixteenth_pending_explicit_length_resolves_after_anchor() {
        // r9-P2-1（探针→回归）对照：16 个显式异源长度可即时核对 → 锚定后
        // 全部排除 → 成功。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 2..18 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"m{index}","turn_id":"t{index}","agent_message":{{"role":"assistant","finish_reason":"max_tokens"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn seventeenth_same_msg_length_still_reports_length() {
        // r8-P0-1 回归（探针→回归）：证据满后到达的第 17 条同源长度帧仍即时
        // 归约报长度——长度判定不依赖证据容量。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..16 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("长度上限")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn terminal_frame_order_keeps_first_content() {
        // r8-P0-3 回归（探针→回归）：终态按帧序取首份非空正文，匿名思考不
        // 改变胜出帧。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"第一份"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"agent_message":{"role":"assistant","thinking_content":"匿名思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","msg_content":"后到"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "第一份");
        assert_eq!(*reasoning_sink.lock().unwrap(), "匿名思考");
    }

    #[test]
    fn overflow_contradiction_at_16th_evidence_limits() {
        // r8-P0-4 回归（探针→回归）：m2/t1 仅 ID 成为第 16 条 → m2 证据
        // t1/t2 矛盾 → 弃载记录无法证明安全 → 本地限额。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for (msg, turn) in [("m3", "t2"), ("m4", "t3"), ("m5", "t4"), ("m6", "t5")] {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"{msg}","turn_id":"{turn}","agent_message":{{"role":"assistant","msg_content":"他轮正文-{msg}"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"弃载正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant","msg_content":"弃载正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..9 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t1","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn overflow_contradiction_beyond_evidence_capacity_limits() {
        // r8-P0-4 回归（探针→回归）：矛盾证据成为第 17 条被弃载 → 证据满，
        // 前缀推断不构成完整证明 → 弃载记录无法证明安全 → 本地限额。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for (msg, turn) in [("m3", "t2"), ("m4", "t3"), ("m5", "t4"), ("m6", "t5")] {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"{msg}","turn_id":"{turn}","agent_message":{{"role":"assistant","msg_content":"他轮正文-{msg}"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"弃载正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant","msg_content":"弃载正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..10 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t1","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn conflict_fillable_on_certain_side_limits_when_evidence_full() {
        // r10-P1-1 行 1：可证明候选（m1/t1 思考）会补位，缺 turn 候选只有
        // 冗余正文——证据满时冲突的消解方向无法确认 → 本地限额；矛盾证据
        // 恰在第 16 槽时按已确认归属交付 m1 思考。
        for filler in [13usize, 14] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            handle_data(
                &mut state,
                r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            for index in 0..filler {
                handle_data(
                    &mut state,
                    &format!(
                        r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                    ),
                    &on_text,
                    &on_reasoning,
                )
                .unwrap();
            }
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            if filler == 14 {
                assert!(matches!(
                    reply.into_outcome(WebVendor::Minimax),
                    Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
                ));
                assert_eq!(*text_sink.lock().unwrap(), "增量正文");
                assert_eq!(*reasoning_sink.lock().unwrap(), "");
            } else {
                assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
                assert_eq!(*text_sink.lock().unwrap(), "增量正文");
                assert_eq!(*reasoning_sink.lock().unwrap(), "思考一");
            }
        }
    }

    #[test]
    fn conflict_fillable_content_on_certain_side_limits() {
        // r10-P1-1 行 2：正文未由增量交付、可证明候选（m1/t1 正文）会补位，
        // 缺 turn 候选只有冗余正文——证据满 → 本地限额；第 16 槽交付 m1
        // 正文。
        for filler in [13usize, 14] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            handle_data(
                &mut state,
                r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","thinking_content":"增量思考","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"聚合正文"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            for index in 0..filler {
                handle_data(
                    &mut state,
                    &format!(
                        r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                    ),
                    &on_text,
                    &on_reasoning,
                )
                .unwrap();
            }
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            if filler == 14 {
                assert!(matches!(
                    reply.into_outcome(WebVendor::Minimax),
                    Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
                ));
                assert_eq!(*text_sink.lock().unwrap(), "");
                assert_eq!(*reasoning_sink.lock().unwrap(), "增量思考");
            } else {
                assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
                assert_eq!(*text_sink.lock().unwrap(), "聚合正文");
                assert_eq!(*reasoning_sink.lock().unwrap(), "增量思考");
            }
        }
    }

    #[test]
    fn conflict_uncertain_prefix_filled_still_limits() {
        // r10-P1-1 行 3：缺 turn 候选被前缀证据补出 t1 后与 m1 互斥，但溢出
        // 的第 17 条证据本可使其歧义/淘汰——准入缺 turn 的候选仍按未决处理
        // → 本地限额；第 16 槽证据判歧义后交付 m1 思考。
        for filler in [12usize, 13] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            handle_data(
                &mut state,
                r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","thinking_content":"思考二"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m2","turn_id":"t1","agent_message":{"role":"assistant"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            for index in 0..filler {
                handle_data(
                    &mut state,
                    &format!(
                        r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                    ),
                    &on_text,
                    &on_reasoning,
                )
                .unwrap();
            }
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            if filler == 13 {
                assert!(matches!(
                    reply.into_outcome(WebVendor::Minimax),
                    Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
                ));
                assert_eq!(*text_sink.lock().unwrap(), "增量正文");
                assert_eq!(*reasoning_sink.lock().unwrap(), "");
            } else {
                assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
                assert_eq!(*text_sink.lock().unwrap(), "增量正文");
                assert_eq!(*reasoning_sink.lock().unwrap(), "思考一");
            }
        }
    }

    #[test]
    fn conflict_uncertain_fillable_but_never_deliverable_succeeds() {
        // r10-P1-2 行 1：缺 turn 思考候选与必须保留的 m1/t1 冗余正文互斥，
        // 消解后无任何聚合补位 → 维持成功语义（两种证据槽位一致）。
        for filler in [13usize, 14] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            handle_data(
                &mut state,
                r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","thinking_content":"思考二"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            for index in 0..filler {
                handle_data(
                    &mut state,
                    &format!(
                        r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                    ),
                    &on_text,
                    &on_reasoning,
                )
                .unwrap();
            }
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
            assert_eq!(*text_sink.lock().unwrap(), "增量正文");
            assert_eq!(*reasoning_sink.lock().unwrap(), "");
        }
    }

    #[test]
    fn conflict_certain_pair_conflict_short_circuits_uncertain() {
        // r10-P1-2 行 2：m1/t1 与 m2/t1 是始终互斥的可证明候选 → 无论 m3
        // 归属如何聚合都无法交付 → 维持既有成功语义（两种证据槽位一致）。
        for filler in [12usize, 13] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            handle_data(
                &mut state,
                r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m2","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考二"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m3","agent_message":{"role":"assistant","thinking_content":"思考三"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            for index in 0..filler {
                handle_data(
                    &mut state,
                    &format!(
                        r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                    ),
                    &on_text,
                    &on_reasoning,
                )
                .unwrap();
            }
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m3","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
            assert_eq!(*text_sink.lock().unwrap(), "增量正文");
            assert_eq!(*reasoning_sink.lock().unwrap(), "");
        }
    }

    #[test]
    fn explicit_conflict_full_evidence_keeps_existing_semantics() {
        // r10-P1-2 对照补全：全显式冲突在证据满（第 17 条溢出）时仍维持既有
        // 成功语义，不限额。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考二"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..15 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn conflict_multi_group_single_overflow_succeeds() {
        // r11-P1 行 1：淘汰 m2、m3 两个互斥组各需一条证据，实际只溢出一条
        // → 消解不可达 → 维持成功语义。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m3","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..13 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn conflict_anonymous_certain_with_multi_group_succeeds() {
        // r11-P1 行 2：匿名候选（—/t1 冗余正文）归属不变、进入可证明全集；
        // m1 思考与全集兼容，但同时淘汰 m2、m3 需两条证据，只溢出一条 →
        // 维持成功语义。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"turn_id":"t1","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m3","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..12 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn conflict_no_anchor_turn_group_needs_two_records() {
        // r11-P1 行 3：答复没有 turn 锚、m2 也没有前缀 turn → 淘汰该组需两
        // 条不同 turn 判歧义，只溢出一条 → 维持成功语义。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..14 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn conflict_two_overflow_records_limit() {
        // r11-P1 对照：两条溢出证据（m2/t2、m3/t3）足以分别淘汰两个互斥组
        // → 可交付组合的消解方向无法确认 → 本地限额。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m3","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..13 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m3","turn_id":"t3","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn conflict_both_turns_retained_delivers_thinking() {
        // r11-P1 对照：两条淘汰证据恰好落在第 15/16 槽（容器未溢出）→ m2、
        // m3 均被锚过滤淘汰 → 交付 m1 思考。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m3","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..11 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m3","turn_id":"t3","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "思考一");
    }

    #[test]
    fn unproven_combo_limits_when_turn_evidence_overflows() {
        // r12-P0 序 1（第 17 槽溢出）：答复无 turn 锚、—/t1 正文候选与缺
        // turn 的 m1 思考候选兼容，但溢出的 m1/t2 可能使两者互斥 → 归并组
        // 合依赖未完备归属 → 本地限额，只保留增量回调。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","agent_message_chunk":{"role":"assistant","thinking_content":"增量思考","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"turn_id":"t1","agent_message":{"role":"assistant","msg_content":"聚合正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"重复思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..14 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "增量思考");
    }

    #[test]
    fn unproven_combo_content_side_limits_when_overflow() {
        // r12-P0 序 2（第 17 槽溢出）：聚合思考候选与缺 turn 正文候选兼容，
        // 溢出的 m1/t2 可能使两者互斥 → 限额，思考不外发。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"聚合思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..14 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn unproven_combo_thinking_side_empty_answer_when_retained() {
        // r12-P0 序 1 对照（第 16 槽留存）：m1/t2 使两候选 turn 互斥 → 不
        // 交付聚合，空答复归因保留增量思考。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","agent_message_chunk":{"role":"assistant","thinking_content":"增量思考","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"turn_id":"t1","agent_message":{"role":"assistant","msg_content":"聚合正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"重复思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..13 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::Web {
                kind: WebErrorKind::EmptyAnswer,
                ..
            })
        ));
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "增量思考");
    }

    #[test]
    fn unproven_combo_conflict_success_when_retained() {
        // r12-P0 序 2 对照（第 16 槽留存）：m1/t2 使两候选互斥 → 维持既有
        // 成功语义，只保留增量正文。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"聚合思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..13 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn unproven_combo_same_turn_delivers_when_retained() {
        // r12-P0 同轮对照（末条 m1/t1 留存于第 16 槽）：缺 turn 候选补出同
        // 轮 t1 → 与 —/t1 候选兼容归并 → 正常交付。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","agent_message_chunk":{"role":"assistant","thinking_content":"增量思考","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"turn_id":"t1","agent_message":{"role":"assistant","msg_content":"聚合正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"重复思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..13 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "聚合正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "增量思考");
    }

    #[test]
    fn unproven_combo_anchored_delivers_both_slots() {
        // r12-P0 锚定对照：chunk 自带 t1 锚 → 组合归属可证明 → 第 16/17 槽
        // 均正常交付。
        for filler in [13usize, 14] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            handle_data(
                &mut state,
                r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","thinking_content":"增量思考","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"turn_id":"t1","agent_message":{"role":"assistant","msg_content":"聚合正文"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"重复思考"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            for index in 0..filler {
                handle_data(
                    &mut state,
                    &format!(
                        r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                    ),
                    &on_text,
                    &on_reasoning,
                )
                .unwrap();
            }
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
            assert_eq!(*text_sink.lock().unwrap(), "聚合正文");
            assert_eq!(*reasoning_sink.lock().unwrap(), "增量思考");
        }
    }

    #[test]
    fn merge_delivery_survives_invalid_overflow_shapes() {
        // r12-P1-1：第 17 条为匿名/仅 turn/仅 msg 时无法影响同 msg 补 turn
        // → 缺 turn 补位检查不触发 → 成功并交付思考。
        for tail in [
            r#"{"type":2,"agent_message":{"role":"assistant"}}"#,
            r#"{"type":2,"turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            r#"{"type":2,"msg_id":"m9","agent_message":{"role":"assistant"}}"#,
        ] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            handle_data(
                &mut state,
                r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            for index in 0..15 {
                handle_data(
                    &mut state,
                    &format!(
                        r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                    ),
                    &on_text,
                    &on_reasoning,
                )
                .unwrap();
            }
            handle_data(&mut state, tail, &on_text, &on_reasoning).unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
            assert_eq!(*text_sink.lock().unwrap(), "增量正文");
            assert_eq!(*reasoning_sink.lock().unwrap(), "思考一");
        }
    }

    #[test]
    fn merge_delivery_limits_on_dual_overflow() {
        // r12-P1-1 对照：第 17 条为双维显式（m1/t2）→ 有效溢出 → 缺 turn 补
        // 位检查触发 → 本地限额。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..15 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "增量正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn known_candidate_evidence_not_budgeted() {
        // r12-P1-2：晚到的 m1/t1 聚合思考候选保留双维 ID → 其溢出记录不计
        // 入淘汰预算 → 第 16/17 槽均只返回增量正文。
        for filler in [14usize, 15] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            handle_data(
                &mut state,
                r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m2","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            for index in 0..filler {
                handle_data(
                    &mut state,
                    &format!(
                        r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                    ),
                    &on_text,
                    &on_reasoning,
                )
                .unwrap();
            }
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"聚合思考"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
            assert_eq!(*text_sink.lock().unwrap(), "增量正文");
            assert_eq!(*reasoning_sink.lock().unwrap(), "");
        }
    }

    #[test]
    fn retained_attribution_survives_purge_thinking_side() {
        // r13-P0 序 1（第 17 槽）：m1/t2 聚合正文候选被 t1 锚淘汰，其归属
        // 记录仍在 → 缺 turn 正文候选补出 t2 被淘汰 → 空答复（与第 16 槽一
        // 致），只保留增量思考。
        for filler in [14usize, 15] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","msg_content":"聚合正文"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            for index in 0..filler {
                handle_data(
                    &mut state,
                    &format!(
                        r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                    ),
                    &on_text,
                    &on_reasoning,
                )
                .unwrap();
            }
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant","msg_content":"异轮正文"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","thinking_content":"增量思考","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            assert!(matches!(
                reply.into_outcome(WebVendor::Minimax),
                Err(LlmError::Web {
                    kind: WebErrorKind::EmptyAnswer,
                    ..
                })
            ));
            assert_eq!(*text_sink.lock().unwrap(), "");
            assert_eq!(*reasoning_sink.lock().unwrap(), "增量思考");
        }
    }

    #[test]
    fn retained_attribution_survives_purge_content_side() {
        // r13-P0 序 2（第 17 槽）：m1/t2 聚合正文候选被淘汰，缺 turn 思考候
        // 选补出 t2 同步淘汰 → 只保留增量正文。
        for filler in [14usize, 15] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"聚合思考"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            for index in 0..filler {
                handle_data(
                    &mut state,
                    &format!(
                        r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                    ),
                    &on_text,
                    &on_reasoning,
                )
                .unwrap();
            }
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant","msg_content":"异轮正文"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
            assert_eq!(*text_sink.lock().unwrap(), "增量正文");
            assert_eq!(*reasoning_sink.lock().unwrap(), "");
        }
    }

    #[test]
    fn retained_id_only_overflow_still_limits() {
        // r13-P0 对照（第 17 槽仅 ID）：m1/t2 仅 ID 未准入 → 预算保留 →
        // 缺 turn 补位检查触发本地限额。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","msg_content":"聚合正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..15 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","thinking_content":"增量思考","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "增量思考");
    }

    #[test]
    fn retained_same_turn_delivers_after_anchor() {
        // r13-P0 同轮对照（第 17 槽带载荷 m1/t1）：归属记录补出 t1 与锚一
        // 致 → 候选兼容归并 → 正常交付。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","msg_content":"聚合正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..15 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"同轮正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","thinking_content":"增量思考","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "聚合正文");
        assert_eq!(*reasoning_sink.lock().unwrap(), "增量思考");
    }

    #[test]
    fn retained_attribution_merge_variant_survives_purge() {
        // r13-P0 归并版：m1/t2 正文+思考归并准入（预算扣两次、记录去重），
        // m1/— 正文随后准入；t1 锚淘汰 m1/t2 候选 → 缺 turn 正文补出 t2 同
        // 步淘汰 → 空答复，无正文回调。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for index in 0..16 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant","msg_content":"异轮正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant","thinking_content":"异轮思考"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","msg_content":"缺轮正文"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        // r14-P2：两帧只占一个留存项、未知预算为 0。
        assert_eq!(state.retained_overflow.len(), 1);
        assert!(state.pending_overflow.is_empty());
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","thinking_content":"增量思考","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::Web {
                kind: WebErrorKind::EmptyAnswer,
                ..
            })
        ));
        assert_eq!(*text_sink.lock().unwrap(), "");
        assert_eq!(*reasoning_sink.lock().unwrap(), "增量思考");
    }

    #[test]
    fn retained_attribution_resolves_ambiguity_both_slots() {
        // r13-P1 序 1（第 16/17 槽）：m1/t1 与 m1/t2 双已知 turn 使缺 turn
        // 思考候选判歧义 → 显式 m1/t2 思考交付。
        for filler in [13usize, 14] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            handle_data(
                &mut state,
                r#"{"type":6,"msg_id":"m1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"思考一"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            for index in 0..filler {
                handle_data(
                    &mut state,
                    &format!(
                        r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                    ),
                    &on_text,
                    &on_reasoning,
                )
                .unwrap();
            }
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant","thinking_content":"思考二"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
            assert_eq!(*text_sink.lock().unwrap(), "增量正文");
            assert_eq!(*reasoning_sink.lock().unwrap(), "思考二");
        }
    }

    #[test]
    fn retained_attribution_fills_known_turn_both_slots() {
        // r13-P1 序 2（第 16/17 槽）：m1/t1 显式思考候选的归属经留存记录参
        // 与补齐 → 冗余正文候选补出同轮 t1，其字段不补位 → 显式思考交付。
        for filler in [14usize, 15] {
            let mut state = StreamState::default();
            let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
            handle_data(
                &mut state,
                r#"{"type":6,"msg_id":"m1","agent_message_chunk":{"role":"assistant","msg_content":"增量正文","finish":true}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","msg_content":"重复正文"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            for index in 0..filler {
                handle_data(
                    &mut state,
                    &format!(
                        r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                    ),
                    &on_text,
                    &on_reasoning,
                )
                .unwrap();
            }
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","thinking_content":"聚合思考"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            handle_data(
                &mut state,
                r#"{"type":2,"msg_id":"m9","turn_id":"t9","agent_message":{"role":"assistant"}}"#,
                &on_text,
                &on_reasoning,
            )
            .unwrap();
            let state = finalize_on_success(state, &on_text, &on_reasoning);
            let reply = build_reply(state);
            assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
            assert_eq!(*text_sink.lock().unwrap(), "增量正文");
            assert_eq!(*reasoning_sink.lock().unwrap(), "聚合思考");
        }
    }

    #[test]
    fn known_pair_in_prefix_not_budgeted() {
        // r14-P1-1 主序：m1/t1 已在证据前缀 → 末帧的双维溢出不计入未知 →
        // 留存 8、待判 0 → 缺 turn 思考经前缀补齐交付。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..15 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        for index in 0..4 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"early{index}","turn_id":"t0","agent_message":{{"role":"assistant","msg_content":"early{index}"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..4 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"late{index}","turn_id":"t1","agent_message":{{"role":"assistant","msg_content":"late{index}"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"delta","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"fallback"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"redundant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(state.retained_overflow.len(), 8);
        assert!(state.pending_overflow.is_empty());
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "delta");
        assert_eq!(*reasoning_sink.lock().unwrap(), "fallback");
    }

    #[test]
    fn unknown_new_pair_at_full_retained_limits() {
        // r14-P1-1 对照：前缀无 m1/t1、留存表满 → 末帧对 ID 无法保存 → 待
        // 判计数保留 → 本地限额。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for index in 0..16 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        for index in 0..4 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"early{index}","turn_id":"t0","agent_message":{{"role":"assistant","msg_content":"early{index}"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..4 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"late{index}","turn_id":"t1","agent_message":{{"role":"assistant","msg_content":"late{index}"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"delta","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"fallback"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"redundant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        // r15-P2：留存恰为 8、待判仅 m1/t1。
        assert_eq!(state.retained_overflow.len(), 8);
        assert_eq!(
            state.pending_overflow,
            vec![("m1".to_string(), "t1".to_string())]
        );
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "delta");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn prefix_hit_frees_retained_slot() {
        // r14-P1-1 对照：early0/t0 已在前缀 → 其载荷帧不入留存表（不重复占
        // 槽）→ 末帧 m1/t1 可入留存表并移除待判 → 成功交付。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for index in 0..15 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"early0","turn_id":"t0","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..4 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"early{index}","turn_id":"t0","agent_message":{{"role":"assistant","msg_content":"early{index}"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":6,"turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        for index in 0..4 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"late{index}","turn_id":"t1","agent_message":{{"role":"assistant","msg_content":"late{index}"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"delta","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"fallback"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"redundant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(state.retained_overflow.len(), 8);
        assert!(state.pending_overflow.is_empty());
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "delta");
        assert_eq!(*reasoning_sink.lock().unwrap(), "fallback");
    }

    #[test]
    fn id_only_first_pending_cleared_by_payload() {
        // r14-P1-2 仅 ID 前置：同对仅 ID 帧先计入待判，随后准入的同对载荷
        // 移除该待判计数 → 成功交付。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for index in 0..16 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"delta","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"redundant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"fallback"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(state.retained_overflow.len(), 1);
        assert!(state.pending_overflow.is_empty());
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "delta");
        assert_eq!(*reasoning_sink.lock().unwrap(), "fallback");
    }

    #[test]
    fn id_only_after_payload_not_counted() {
        // r14-P1-2 仅 ID 后置：对 ID 已在留存表 → 重复仅 ID 帧不计入未知 →
        // 成功交付。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for index in 0..16 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"delta","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"redundant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"fallback"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(state.retained_overflow.len(), 1);
        assert!(state.pending_overflow.is_empty());
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(reply.into_outcome(WebVendor::Minimax).is_ok());
        assert_eq!(*text_sink.lock().unwrap(), "delta");
        assert_eq!(*reasoning_sink.lock().unwrap(), "fallback");
    }

    #[test]
    fn unknown_foreign_turn_id_only_limits() {
        // r14-P1-2 对照：末尾仅 ID 帧为未知 m1/t2 → 待判计数保留 → 本地限
        // 额，只保留增量正文。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for index in 0..16 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"delta","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t1","agent_message":{"role":"assistant","msg_content":"redundant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"fallback"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        // r15-P2：留存仅 m1/t1、待判仅 m1/t2。
        assert_eq!(
            state.retained_overflow,
            vec![("m1".to_string(), "t1".to_string())]
        );
        assert_eq!(
            state.pending_overflow,
            vec![("m1".to_string(), "t2".to_string())]
        );
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "delta");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn eighth_inlist_pair_admitted_clears_pending() {
        // r15-P2 对照 a：第 8 个未知对带载荷直接准入 → 入留存并移出待判 →
        // 预算 7；终态按剩余待判报限额。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for index in 0..16 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        for index in 2..9 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"m{index}","turn_id":"t{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m9","turn_id":"t9","agent_message":{"role":"assistant","msg_content":"ninth"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"fallback"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"delta","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert!(!state.source_evidence_overflow_capped);
        assert_eq!(
            state.retained_overflow,
            vec![("m9".to_string(), "t9".to_string())]
        );
        assert_eq!(
            state.pending_overflow,
            (2..9)
                .map(|index| (format!("m{index}"), format!("t{index}")))
                .collect::<Vec<_>>()
        );
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "delta");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn ninth_outlist_pair_with_payload_not_retained() {
        // r15-P1 主序对照：第 9 个未知对带载荷在封顶时未入列 → 返回 false →
        // 准入不写留存表；锚淘汰该候选后无从补齐 → 本地限额。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for index in 0..16 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        for index in 2..10 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"m{index}","turn_id":"t{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","turn_id":"t2","agent_message":{"role":"assistant","msg_content":"foreign"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"fallback"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"delta","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert!(state.source_evidence_overflow_capped);
        assert_eq!(
            state.pending_overflow,
            (2..10)
                .map(|index| (format!("m{index}"), format!("t{index}")))
                .collect::<Vec<_>>()
        );
        assert!(state.retained_overflow.is_empty());
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "delta");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn capped_then_inlist_pair_admitted_keeps_budget() {
        // r15-P2 对照 c：先封顶，再准入名单内对 → 入留存但保守不移除待判 →
        // 预算保持 8，终态报限额。
        let mut state = StreamState::default();
        let (text_sink, on_text, reasoning_sink, on_reasoning) = sinks();
        for index in 0..16 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"u{index}","turn_id":"u{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        for index in 2..10 {
            handle_data(
                &mut state,
                &format!(
                    r#"{{"type":2,"msg_id":"m{index}","turn_id":"t{index}","agent_message":{{"role":"assistant"}}}}"#
                ),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        }
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m10","turn_id":"t10","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        // 封顶后重发名单内仅 ID 帧（r16-P2-1）：成员不变。
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m2","turn_id":"t2","agent_message":{"role":"assistant"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m9","turn_id":"t9","agent_message":{"role":"assistant","msg_content":"ninth"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":2,"msg_id":"m1","agent_message":{"role":"assistant","thinking_content":"fallback"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":6,"msg_id":"m1","turn_id":"t1","agent_message_chunk":{"role":"assistant","msg_content":"delta","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert!(state.source_evidence_overflow_capped);
        assert_eq!(
            state.retained_overflow,
            vec![("m9".to_string(), "t9".to_string())]
        );
        assert_eq!(
            state.pending_overflow,
            (2..10)
                .map(|index| (format!("m{index}"), format!("t{index}")))
                .collect::<Vec<_>>()
        );
        let state = finalize_on_success(state, &on_text, &on_reasoning);
        let reply = build_reply(state);
        assert!(matches!(
            reply.into_outcome(WebVendor::Minimax),
            Err(LlmError::BadResponse(message)) if message.contains("响应超过本地限额")
        ));
        assert_eq!(*text_sink.lock().unwrap(), "delta");
        assert_eq!(*reasoning_sink.lock().unwrap(), "");
    }

    #[test]
    fn chunk_embedded_length_is_recorded() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","finish_reason":"max_tokens"}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(state.vendor_stop.as_deref(), Some("length"));
    }

    #[test]
    fn business_error_wins_over_done() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        handle_data(
            &mut state,
            r#"{"type":6,"agent_message_chunk":{"role":"assistant","finish":true}}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        handle_data(
            &mut state,
            r#"{"type":9,"status":3}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(end_state(&state), StreamEnd::BusinessError);
    }

    #[test]
    fn model_object_reasoning_branches_match_catalog_capability() {
        // 2026-12-05 三分支（chat body）：显式关闭 → reasoning:false；
        // 有档位 → reasoning:true + effort 透传；无档位（M3 switchable）→
        // 省略 reasoning（服务端默认开），旧逻辑发 false 会关掉 M3 思考。
        let levels = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let off = model_object("M", 512_000, &levels(&["off", "high"]), Some("off"));
        assert_eq!(off["reasoning"], json!(false));
        assert!(off.get("thinking").is_none());

        let on = model_object("M", 512_000, &levels(&["low", "high"]), Some("high"));
        assert_eq!(on["reasoning"], json!(true));
        assert_eq!(on["thinking"], json!({"effort": "high"}));

        // 目录未声明档位且未显式关闭：不发 reasoning（M3 服务端默认开思考）。
        let server_default = model_object("MiniMax-M3", 400_000, &levels(&[]), None);
        assert!(server_default.get("reasoning").is_none());
        assert!(server_default.get("thinking").is_none());
        assert_eq!(server_default["context_limit"], json!(400_000));
    }

    #[test]
    fn catalog_parses_top_level_models_array_from_web_config() {
        // 2026-12-05 真机实测（国内站 /config 重放）：顶层键 models/beta/
        // onboarding/ask_user_policy/base_resp，models 是顶层数组——旧解析读
        // providers[].config.models（mcode 形状）→ 永远「目录为空」→ 选择器
        // 永远「模型列表未刷新」。形状逐字段对齐实测条目。
        let body = json!({
            "models": [
                {
                    "effort_options": ["default", "low", "medium", "high", "xhigh", "max"],
                    "default_effort": "default",
                    "provider_id": "minimax",
                    "display_name": "M4",
                    "context_limit": 400000,
                    "thinking_config": {"mode": "forced_on"},
                    "context_window_option_hints": {"1000000": "higher_usage"},
                    "model_id": "MiniMax-M4",
                    "supported_variants": ["", "thinking"],
                    "context_window_options": [400000, 1000000]
                },
                {
                    "supported_variants": ["", "thinking"],
                    "thinking_config": {"mode": "switchable", "default_value": "true"},
                    "provider_id": "minimax",
                    "model_id": "MiniMax-M3",
                    "display_name": "M3",
                    "context_limit": 400000
                }
            ],
            "beta": {"contextWindowUsage": true},
            "onboarding": {},
            "ask_user_policy": {},
            "base_resp": {"status_code": 0, "status_msg": ""}
        });
        let parsed = parse_config_catalog(&body).unwrap();
        assert_eq!(parsed.len(), 2);
        // M4：forced_on → 不发布 off；`default` 不发布（＝未选择语义）；
        // 其余档位忠实发布（含 xhigh，展示名「极高」与 max 可区分）。
        let m4 = &parsed[0];
        assert_eq!(m4.vendor_model, "MiniMax-M4");
        assert_eq!(m4.label, "MiniMax · M4");
        assert_eq!(
            m4.thinking_levels,
            ["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(m4.context_length, 400_000);
        // M3：无 effort_options → 空档位（不可调）。
        let m3 = &parsed[1];
        assert_eq!(m3.vendor_model, "MiniMax-M3");
        assert!(m3.thinking_levels.is_empty());
        assert_eq!(m3.context_length, 400_000);
        // 响应无 modalities 且附件通道未开放 → 能力不发布。
        assert!(!m4.vision);
        assert!(!m4.files);
    }

    #[test]
    fn catalog_fails_whole_pull_on_broken_entries() {
        // 条目严格校验：坏条目让整次拉取失败保留旧快照——跳过坏行发布会
        // 拿半份目录覆盖可用旧目录。
        for broken in [
            // 缺 model_id
            json!({"models": [{"display_name": "X", "context_limit": 400000}],
                   "base_resp": {"status_code": 0}}),
            // context_limit 缺失
            json!({"models": [{"model_id": "MiniMax-M4", "display_name": "M4"}],
                   "base_resp": {"status_code": 0}}),
            // context_limit 不大于本地输出预算（8192）
            json!({"models": [{"model_id": "MiniMax-M4", "context_limit": 8192}],
                   "base_resp": {"status_code": 0}}),
        ] {
            assert!(parse_config_catalog(&broken).is_err(), "{broken}");
        }
    }

    #[test]
    fn catalog_rejects_business_error_and_missing_models() {
        let model = |limit: i64| {
            json!({"models": [{"model_id": "MiniMax-M4", "display_name": "M4",
                               "context_limit": limit}],
                   "base_resp": {"status_code": 0}})
        };
        // base_resp.status_code 非 0 = 业务错误，不发布空列表冒充成功。
        let business_error = json!({"models": [{"model_id": "MiniMax-M4", "context_limit": 400000}],
                                    "base_resp": {"status_code": 1022100011}});
        assert!(parse_config_catalog(&business_error).is_err());
        // r1 评审 P2-1：两处信封字段**都**检查——base_resp=0 不能遮蔽
        // statusInfo=非 0；字符串数字按值判；未知类型 fail-closed；null 放行。
        let shadowed = json!({"models": [{"model_id": "MiniMax-M4", "context_limit": 400000}],
                              "base_resp": {"status_code": 0},
                              "statusInfo": {"code": 7}});
        assert!(
            parse_config_catalog(&shadowed).is_err(),
            "statusInfo=7 被放行"
        );
        let string_zero = json!({"models": [{"model_id": "MiniMax-M4", "context_limit": 400000}],
                                 "statusInfo": {"code": "0"}});
        assert!(parse_config_catalog(&string_zero).is_ok());
        let string_bad = json!({"models": [{"model_id": "MiniMax-M4", "context_limit": 400000}],
                                "statusInfo": {"code": "1022100011"}});
        assert!(parse_config_catalog(&string_bad).is_err());
        let type_bad = json!({"models": [{"model_id": "MiniMax-M4", "context_limit": 400000}],
                              "statusInfo": {"code": true}});
        assert!(
            parse_config_catalog(&type_bad).is_err(),
            "未知业务码类型应 fail-closed"
        );
        let null_code = json!({"models": [{"model_id": "MiniMax-M4", "context_limit": 400000}],
                               "base_resp": {"status_code": null}});
        assert!(parse_config_catalog(&null_code).is_ok());
        // 缺 models 数组：结构异常。
        assert!(parse_config_catalog(&json!({"beta": {}})).is_err());
        // models 空数组：列表为空。
        assert!(parse_config_catalog(&json!({"models": []})).is_err());
        // 窗口下限按运行时预算倒推（8192+512）：8704 会让输入预算归零 → 拒绝。
        assert!(parse_config_catalog(&model(8_704)).is_err());
        assert!(parse_config_catalog(&model(8_705)).is_ok());
    }

    #[test]
    fn catalog_dedupes_repeated_model_ids() {
        // 同 id 跨条目重复按首现保留（MiMo 轮教训）。
        let body = json!({
            "models": [
                {"model_id": "MiniMax-M4", "display_name": "M4", "context_limit": 400000},
                {"model_id": "MiniMax-M4", "display_name": "M4-dup", "context_limit": 400000}
            ],
            "base_resp": {"status_code": 0}
        });
        let parsed = parse_config_catalog(&body).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].label, "MiniMax · M4");
    }
}
