//! ChannelEventSink —— agent loop 的 LlmEvent 流到 IM 平台的聚合节流桥
//! (spec: docs/superpowers/specs/2026-08-21-im-channels-design.md)。
//!
//! 职责切分:
//! - `ChannelEventSink`(实现 `LlmEventSink`):**同步**入口。emit
//!   里只做文本累计 + `UnboundedSender::send`,绝不 await、绝不阻塞
//!   agent loop。
//! - `spawn_writer` 返回的 writer task:**所有异步工作**(Delta 节流
//!   合并刷新、Finish/Error 直发、10 分钟兜底强制 Finish)都在这里。
//!
//! 映射规则:TextDelta → 累计 + Delta;ToolCallStarted → 只登记
//! id→name,**不上屏**;ToolCallCompleted 带 error → 一行
//! `ToolStatus("⚠️ {name} …")`(只报失败/被拦截,2026-09-11 用户
//! 反馈:旧行为每回合最多 12 条「🔧 {name}」独立消息堆在答案卡片
//! 下方,对 IM 用户零价值),成功/被中断完成不上屏;ChatFinished
//! {error:None} → Finish(累计全文),finish_reason="aborted" →
//! **Interrupted**(累计全文,2026-09-05 review:abort 轮此前映射成
//! 普通 Finish,被 signal-prev 取消的旧 turn 会把占位卡刷成「假装
//! 正常完成」或留下永久「思考中…」死卡);ChatFinished{error:Some}
//! → Error(msg);ChatFinished.warnings 非空时以一行「⚠️ …」附在
//! 终态文本尾部(此前静默丢弃);UserMessageCommitted → UserEcho
//! (content)(2026-08-22 镜像:桌面用户输入回显到 IM);
//! TuiControlGrantRequested / AgentConfigEditRequested → GrantRequest
//! (2026-08-22 P2:授权请求卡片,sink 只组 fingerprint 与裸数据,
//! locale 文案由 transport 渲染层拼)。ReasoningDelta 与其余事件对
//! IM 不可见,直接忽略。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

use crate::llm::agent_events::LlmEventSink;
use crate::llm::events::LlmEvent;

use super::outbound::{ChannelTransport, OutboundUpdate, TaggedUpdate};

/// tab 展示名共享表(2026-10-01,授权卡片可辨识标签):pane_id → 前端
/// 推送的组合标签(实例 ID + 项目/cwd 尾段,组合逻辑在前端
/// `agentIdentity.ts` 只有一份,Rust 只存成品字符串)。与桌面共享
/// `shared_tasks` 同款快照语义:`channel_set_tab_titles` 全量替换写入,
/// sink 在授权卡片 detail 组装时读。parking_lot 无毒化问题,适合跨
/// task 共享(channel_tauri last_error 先例)。
pub type SharedTabTitles = Arc<parking_lot::RwLock<HashMap<String, String>>>;

/// 空表(测试 / 无桌面联动的调用方)。
pub fn new_shared_tab_titles() -> SharedTabTitles {
    Arc::new(parking_lot::RwLock::new(HashMap::new()))
}

/// tab 展示名:推送的组合标签优先(空串视同缺失),缺失回退 tab id
/// 前 8 位(与 channel_tauri 既有的 notify / host 注入文本展示名同一
/// 语义 —— 2026-10-01 起该私有副本收编为本函数,单一实现)。
pub fn tab_display(titles: &HashMap<String, String>, tab_id: &str) -> String {
    match titles.get(tab_id) {
        Some(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => tab_id.chars().take(8).collect(),
    }
}

/// 跨机授权卡片发送生命周期元数据（供飞书等渠道追踪卡片 `message_id`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteGrantCardMeta {
    pub grant_id: String,
    pub device_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    pub conversation_id: Option<String>,
}

/// 跨机授权卡片发送钩子：在卡片发送前、收到平台 `message_id` 回执后、以及发送失败时触发。
pub trait RemoteGrantCardHook: Send + Sync {
    fn on_sending(&self, chat_id: &str, meta: &RemoteGrantCardMeta);
    fn on_sent(&self, chat_id: &str, meta: &RemoteGrantCardMeta, message_id: String);
    fn on_send_failed(&self, chat_id: &str, meta: &RemoteGrantCardMeta);
}

/// 经由 mpsc 送往 writer task 的单个条目。包含一条 `OutboundUpdate` 以及
/// 跨机授权卡片可选的内部追踪元数据；代次(generation)不在条目里 —— 由
/// [`spawn_writer`] / [`spawn_writer_with_grant_hook`] 的参数统一下发,
/// writer 在投递前包成 `TaggedUpdate`(final review F1)。
#[derive(Debug)]
pub struct SinkItem {
    pub update: OutboundUpdate,
    pub remote_grant_meta: Option<RemoteGrantCardMeta>,
}

impl SinkItem {
    fn new(update: OutboundUpdate) -> Self {
        Self {
            update,
            remote_grant_meta: None,
        }
    }

    fn with_remote_grant(update: OutboundUpdate, meta: RemoteGrantCardMeta) -> Self {
        Self {
            update,
            remote_grant_meta: Some(meta),
        }
    }
}

/// 无活动兜底时长:writer task 超过该时长仍未收到 Finish/Error 就
/// 强制发送 Finish 收尾,防止单边挂死的会话永久占住 IM 消息。
pub const FORCED_FINISH_AFTER: Duration = Duration::from_secs(10 * 60);

/// agent loop → writer task 的同步入口。见模块头注释的职责切分。
pub struct ChannelEventSink {
    tx: UnboundedSender<SinkItem>,
    text: Mutex<String>,
    /// tool_call_id → 工具名(仅本 turn 内存态)。2026-09-11:工具调用
    /// 默认不上屏,只在失败/被拦截时用名字报一行 —— 而
    /// `ToolCallCompleted` 事件本身不带 name,必须靠 started 回填。
    tool_names: Mutex<HashMap<String, String>>,
    /// tx.send 失败的一次性留痕标记(2026-09-05 review:writer 退出后
    /// sink 侧的发送失败此前是 `let _ =` 纯静默 —— agent loop 还在跑,
    /// 出站已死,整轮零送达零留痕)。每 sink 实例(= 每 turn)只记一条。
    send_failure_logged: AtomicBool,
    /// tab 展示名表(2026-10-01):授权卡片 detail 的 tab 字段据此把裸
    /// paneId 换成组合标签(实例 ID + 项目/cwd 尾段);指纹保留裸
    /// paneId 不动(回调路由按 paneId 找授权表)。
    tab_titles: SharedTabTitles,
}

impl ChannelEventSink {
    /// 节流间隔(`throttle`:生产 1s、测试 10ms)只由 [`spawn_writer`]
    /// 消费 —— sink 是纯同步入口,不持有该值(review Fix 3:构造参数
    /// 原先以 `_throttle` 形态传入但被忽略,已删)。
    pub fn new(tx: UnboundedSender<SinkItem>) -> Arc<Self> {
        Self::with_tab_titles(tx, new_shared_tab_titles())
    }

    /// 生产路径构造:注入与桌面共享的 tab 展示名表(channel_tauri 装配
    /// TurnConfig / 镜像 sink 时传入 `ChannelState` 持有的同一份 Arc)。
    pub fn with_tab_titles(
        tx: UnboundedSender<SinkItem>,
        tab_titles: SharedTabTitles,
    ) -> Arc<Self> {
        Arc::new(Self {
            tx,
            text: Mutex::new(String::new()),
            tool_names: Mutex::new(HashMap::new()),
            send_failure_logged: AtomicBool::new(false),
            tab_titles,
        })
    }
}

/// `ToolCallCompleted.stage` → IM 失败提示短语(2026-09-11)。
/// stage 取值见 `llm/events.rs::ToolCallCompleted`("policy" | "safety"
/// | "denied" | "exec" | "timeout" | "invalid_args" | "not_found" |
/// "target_not_found" | "aborted",以及 tavily 限流等;denied 是
/// `DeniedStage::Other` 的映射,当前不可达、保留为穷尽性防御)。
/// 2026-09-29:target_not_found(工具在、目标没了,如 tab 已关闭)
/// 从 not_found 分出 —— 此前 tab 滚动日志缺失被误报成「工具不存在」。
/// 未知值兜底「执行失败」——
/// 新增 stage 不炸不漏;`None` = 这条完成事件不值得打扰 IM 用户
/// (用户自己按了停止 / 被新消息取代的中止)。错误 message 刻意不带:
/// 出站不经 scrub,exec 类文案可能含工具输出/路径,不上 IM。
fn tool_failure_phrase(stage: &str) -> Option<&'static str> {
    match stage {
        "aborted" => None,
        "policy" | "safety" | "denied" => Some("被安全策略拦截"),
        "timeout" => Some("执行超时"),
        "invalid_args" => Some("参数无效"),
        "not_found" => Some("工具不存在"),
        "target_not_found" => Some("目标不存在(可能已关闭)"),
        "tavily_rate_limit" => Some("请求过于频繁"),
        _ => Some("执行失败"),
    }
}

/// ChatFinished.warnings 此前被静默丢弃(2026-09-05 review):非空时
/// 以一行「⚠️ …」附到终态文本尾部(Finish / Interrupted / Error 同)。
fn append_warnings(text: &mut String, warnings: &Option<Vec<String>>) {
    let Some(w) = warnings else { return };
    if w.is_empty() {
        return;
    }
    text.push_str("\n\n⚠️ ");
    text.push_str(&w.join(";"));
}

/// 授权卡片指纹的签发时刻(unix 秒,2026-09-06 TTL 加固)。与
/// feishu_ws.rs 的活性观测同款:墙钟即可(睡眠唤醒跳变无妨,TTL
/// 判定容差远大于此)。
fn grant_fingerprint_issued_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// tx.send 失败的一次性 app_log(emit 是同步路径,落盘 spawn 出去
/// fire-and-forget;无 runtime 上下文时跳过 —— 日志绝不能影响主链路)。
fn note_sink_channel_closed() {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async {
            let _ = crate::app_log::io::append_line(
                "channel",
                "warn",
                serde_json::json!({
                    "event": "sink_channel_closed",
                    "error": "writer 已退出,后续 LLM 事件出站被丢弃",
                }),
            )
            .await;
        });
    }
}

impl LlmEventSink for ChannelEventSink {
    fn emit(&self, event: LlmEvent) {
        // 同步入口只做两件事:累计正文、往 channel 塞条目。
        // 发送失败(channel 已关闭,writer 退出)记一条一次性 app_log
        // (2026-09-05 review,此前纯 `let _ =` 零留痕)—— IM 推送
        // 不应反过来打断 agent loop,故不上抛不 panic。
        let item = match event {
            LlmEvent::TextDelta { delta, .. } => {
                // v2.1.10 review R2:与 pty_tauri 惯例对齐,poison 后取内层
                // 值继续 —— emit 在 agent loop 同步路径上,poison panic 会
                // 连带炸掉整个 turn。
                self.text
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_str(&delta);
                SinkItem::new(OutboundUpdate::Delta(delta))
            }
            LlmEvent::ToolCallStarted {
                tool_call_id, name, ..
            } => {
                // 2026-09-11:工具调用不再逐条上屏(旧行为每回合最多
                // 12 条「🔧 name」,且答案卡片先创建、工具消息后发,
                // 全堆在回复下方)。只登记 id→name,失败时回填名字。
                let mut names = self.tool_names.lock().unwrap_or_else(|e| e.into_inner());
                // 防御性上限:正常单回合 ≤24;完成事件缺失时也不让
                // 映射无界增长。
                if names.len() >= 64 {
                    names.clear();
                }
                names.insert(tool_call_id, name);
                return;
            }
            // 只报失败/被拦截(2026-09-11 用户反馈)。成功完成静默;
            // stage="aborted"(用户停止 / 被新消息取代)也静默 ——
            // 整轮已有 Interrupted 收尾,单条工具提示是纯噪音。
            LlmEvent::ToolCallCompleted {
                tool_call_id,
                error: Some(_),
                stage,
                ..
            } => {
                let name = self
                    .tool_names
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&tool_call_id)
                    .unwrap_or_else(|| "工具".to_string());
                match tool_failure_phrase(&stage) {
                    Some(phrase) => {
                        SinkItem::new(OutboundUpdate::ToolStatus(format!("⚠️ {name} {phrase}")))
                    }
                    None => return,
                }
            }
            LlmEvent::ToolCallCompleted {
                tool_call_id,
                error: None,
                ..
            } => {
                self.tool_names
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&tool_call_id);
                return;
            }
            LlmEvent::ChatFinished {
                error: None,
                finish_reason,
                warnings,
                ..
            } => {
                let mut full =
                    std::mem::take(&mut *self.text.lock().unwrap_or_else(|e| e.into_inner()));
                append_warnings(&mut full, &warnings);
                // aborted(signal-prev / 渠道 stop 取消)→ Interrupted:
                // transport 据此把卡片/流式消息收尾成「已中断」语义,
                // 而不是假装正常完成(2026-09-05 review)。
                if finish_reason == "aborted" {
                    SinkItem::new(OutboundUpdate::Interrupted(full))
                } else if finish_reason == "error" {
                    // 2026-09-07(review round-4 H-2/I-5):provider SSE
                    // 无细节报错(kaya-core agent.rs 的 FinishReason::Error
                    // 空文本发射点;⚠️ I-6 核实其当前全仓零生产者,属
                    // vestigial 防御 —— 留给未来 provider 的保险)——
                    // 与 aborted 同款「不假装正常完成」。无详情是语义态
                    // 而非详情字符串:出站 ErrorNoDetail 语义变体,locale
                    // 文案由 transport 渲染(与 Interrupted 同一惯例)。
                    SinkItem::new(OutboundUpdate::ErrorNoDetail)
                } else {
                    SinkItem::new(OutboundUpdate::Finish(full))
                }
            }
            LlmEvent::ChatFinished {
                error: Some(err),
                warnings,
                ..
            } => {
                let mut err = err;
                append_warnings(&mut err, &warnings);
                SinkItem::new(OutboundUpdate::Error(err))
            }
            // 桌面用户输入的镜像回显(2026-08-22):直发,不进正文累计。
            // 2026-10-07(IM 镜像降噪 ①):host 回合(coding 监控 / 授权
            // 补回合 / 定时任务)的 content 是完整 LLM 指令(terminal_read
            // 用法 / 「不要擅自代为批准」等纪律文案),此前 IM 侧回显全文
            // 是「飞书比桌面密」的最大来源;现在事件带 display_content
            // (前端 displayText 一句话,与桌面 banner 同源)时回显摘要,
            // 普通用户消息(None)回显 content 全文不变。
            LlmEvent::UserMessageCommitted {
                content,
                display_content,
                ..
            } => SinkItem::new(OutboundUpdate::UserEcho(
                display_content
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(content),
            )),
            // 授权请求(2026-08-22 P2):sink 不知 locale,只组 fingerprint
            // 与裸数据串;title 传类型码("tw"/"ce"),locale 文案由
            // transport 渲染层(feishu.rs)按配置拼。
            // 2026-09-06(授权卡 TTL):指纹带 `iat` 签发时刻(unix 秒)——
            // 回调侧(channel_tauri dispatch_card_action)据此拒批超过
            // 1 小时的旧卡片;旧格式(无 iat)一律按过期处理。
            LlmEvent::TuiControlGrantRequested {
                conversation_id,
                tab_id,
                agent_id,
                pid,
                grant_id,
                device_id,
                device_name,
                generation,
                preview,
                ..
            } => {
                // 只要携带任意远程扩展字段就按远程授权处理：缺必填字段或标识非法时
                // 必须 fail-closed 静默丢弃，绝不降级发成本机 "tw" 卡片。
                let is_remote = grant_id.is_some()
                    || device_id.is_some()
                    || device_name.is_some()
                    || generation.is_some()
                    || preview.is_some();
                if is_remote {
                    let (Some(grant_id), Some(device_id), Some(generation)) =
                        (grant_id, device_id, generation)
                    else {
                        return;
                    };
                    if !crate::remote::peer_protocol::is_valid_peer_id(&grant_id)
                        || !crate::remote::peer_protocol::is_valid_peer_id(&device_id)
                        || !crate::history::io::is_valid_tab_id(&tab_id)
                        || !crate::remote::peer_protocol::is_valid_peer_id(&agent_id)
                        || agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID
                        || !crate::remote::peer_protocol::is_valid_peer_generation(&generation)
                    {
                        return;
                    }
                    let dev_label = crate::llm::tools::clean_remote_device_name(
                        device_name.as_deref().unwrap_or_default(),
                        &device_id,
                        true,
                        crate::llm::scrub::ScrubLevel::Strict,
                    );
                    // 远程授权卡的 tab_id 属于对端机器，严禁读取本机 `self.tab_titles`（防跨机碰撞
                    // 导致本机未 Strict 脱敏的 tab 标题/项目名/PII 泄漏至飞书卡片）。
                    let tab_label = crate::llm::tools::scrub_remote_single_line(
                        &tab_id,
                        true,
                        crate::llm::scrub::ScrubLevel::Strict,
                    );
                    let mut detail = format!(
                        "device={dev_label} ({device_id}) tab={tab_label} agent={agent_id}"
                    );
                    if let Some(raw_preview) = preview.as_deref() {
                        let single = crate::llm::tools::scrub_remote_single_line(
                            raw_preview,
                            true,
                            crate::llm::scrub::ScrubLevel::Strict,
                        );
                        if !single.is_empty() {
                            const MAX_REMOTE_GRANT_PREVIEW_CHARS: usize = 200;
                            let bounded = if single.chars().count() > MAX_REMOTE_GRANT_PREVIEW_CHARS
                            {
                                let prefix: String = single
                                    .chars()
                                    .take(MAX_REMOTE_GRANT_PREVIEW_CHARS - 3)
                                    .collect();
                                format!("{prefix}...")
                            } else {
                                single
                            };
                            detail.push_str(&format!(" preview={bounded}"));
                        }
                    }
                    let meta = RemoteGrantCardMeta {
                        grant_id: grant_id.clone(),
                        device_id: device_id.clone(),
                        pane_id: tab_id.clone(),
                        agent_id: agent_id.clone(),
                        generation: generation.clone(),
                        conversation_id: (!conversation_id.trim().is_empty())
                            .then_some(conversation_id),
                    };
                    SinkItem::with_remote_grant(
                        OutboundUpdate::GrantRequest {
                            title: "tw".into(),
                            detail,
                            fingerprint: serde_json::json!({
                                "t": "tw",
                                "grant_id": grant_id,
                                "device_id": device_id,
                                "pane_id": tab_id,
                                "agent_id": agent_id,
                                "generation": generation,
                                "iat": grant_fingerprint_issued_now(),
                            })
                            .to_string(),
                        },
                        meta,
                    )
                } else {
                    SinkItem::new(OutboundUpdate::GrantRequest {
                        title: "tw".into(),
                        // 2026-10-01(授权卡片可辨识标签):detail 的 tab 字段用
                        // 前端推送的组合标签(实例 ID + 项目/cwd 尾段),与桌面
                        // 授权卡片同字节;查不到回退 id 前 8 位(tab_display
                        // 既有语义)。指纹必须保留裸 tab_id —— 卡片回调按
                        // paneId 路由 control_grant_respond。
                        detail: format!(
                            "tab={} agent={agent_id} pid={pid}",
                            tab_display(&self.tab_titles.read(), &tab_id)
                        ),
                        fingerprint: serde_json::json!({
                            "t": "tw", "tab": tab_id, "agent": agent_id, "pid": pid,
                            "iat": grant_fingerprint_issued_now(),
                        })
                        .to_string(),
                    })
                }
            }
            LlmEvent::AgentConfigEditRequested {
                conversation_id,
                agent_id,
                path,
                keys,
                ..
            } => SinkItem::new(OutboundUpdate::GrantRequest {
                title: "ce".into(),
                detail: format!("agent={agent_id} path={path} keys={}", keys.join(",")),
                fingerprint: serde_json::json!({
                    "t": "ce", "conv": conversation_id, "agent": agent_id,
                    "path": path, "keys": keys,
                    "iat": grant_fingerprint_issued_now(),
                })
                .to_string(),
            }),
            // ReasoningDelta 等其余事件对 IM 不可见。
            _ => return,
        };
        if self.tx.send(item).is_err() && !self.send_failure_logged.swap(true, Ordering::Relaxed) {
            note_sink_channel_closed();
        }
    }
}

/// Finish 投递失败的降级补偿文案(2026-08-31 review W2-2b):卡片/流式
/// 通道挂掉时,用户至少要知道「回复已生成」并去哪看。writer 不持有
/// locale(与 sink 不持有同理),沿用 IM 出站的中文默认先例
/// (feishu.rs「⚠️ kaya 出错了」)。
const FINISH_FALLBACK_TEXT: &str =
    "⚠️ 回复已生成,但消息卡片更新失败 —— 请打开 kaya 桌面端查看,或重新发送消息。";

/// 单次投递失败的统一处理(2026-08-31 review W2-2a):此前所有
/// `send_update` 失败被 `let _ =` 吞掉 —— 网络故障期间整轮回复静默
/// 丢失且零留痕。现在按错误文本去重落 app_log(同 ConnErrorLog 的
/// 去重骨架:同文本只记第一行,防 Delta 刷爆),并保留 stderr 一行
/// (macOS 终端启动可见)。
async fn note_delivery_failure(
    err_log: &mut super::ConnErrorLog,
    chat_id: &str,
    update_kind: &str,
    err: &str,
) {
    eprintln!("[channel] outbound {update_kind} delivery failed (chat {chat_id}): {err}");
    err_log
        .log_event_on_change("outbound_delivery_failed", update_kind, err)
        .await;
}

/// Finish 投递失败的降级补偿(2026-08-31 review W2-2b):补发一条纯文本
/// 告知。补发失败只记日志,不再递归补偿。
async fn finish_fallback_push(
    transport: &Arc<dyn ChannelTransport>,
    chat_id: &str,
    err_log: &mut super::ConnErrorLog,
) {
    if let Err(e) = transport.push_text(chat_id, FINISH_FALLBACK_TEXT).await {
        note_delivery_failure(err_log, chat_id, "finish_fallback", &e).await;
    }
}

/// 启动 writer task:从 `rx` 消费条目并经 transport 推送到 IM 平台。
///
/// `generation` 是本轮 turn 的代次(`inbound::run_im_turn` 经
/// [`super::outbound::next_generation`] 分配,Start 直发用的是同一个
/// 值):writer 把每条更新包成 `TaggedUpdate` 再投递,transport 据此
/// 丢弃旧 turn 的残余更新(signal-prev 重叠场景,final review F1)。
///
/// `throttle` 是 Delta 节流间隔(生产 1s、测试 10ms),writer task
/// 用它做合并刷新;[`ChannelEventSink::new`] 不持有该值(sink 是纯
/// 同步入口,构造参数已删,review Fix 3)。
///
/// 行为:
/// - 首个 Delta 立即刷新(让用户尽快看到回复开头);此后距上次
///   刷新不足 `throttle` 的增量先攒着,到点合并成一次刷新。
/// - Finish / Interrupted / Error / ToolStatus / Start / GrantRequest
///   直发,不经节流。Error 直发前先把 pending 增量刷出去
///   (2026-09-05 review:此前 Error 直接覆盖,pending 里的半截
///   正文永久丢失,用户连「写了一半」都看不到)。
/// - 总时长超过 [`FORCED_FINISH_AFTER`] 仍没收尾的,强制发送
///   Finish(累计全文 + 「(超时截断)」标记)后退出 —— 兜底防单边
///   挂死的会话把 IM 消息永久留在中间态;触发时写 warn 级 app_log
///   (2026-09-05 review:此前兜底零留痕,复发不可排查)。
///
/// **watchdog(2026-09-05 review)**:writer 本体 panic 此前无人感知
/// —— tokio 默认 hook 只在 stderr 打横幅(Windows GUI 构建无人接收),
/// sink 侧后续事件全进关闭的 channel,整轮回复静默丢失。现在
/// spawn 两层:内层跑 [`writer_loop`],外层监督 JoinHandle —— panic
/// 时尽力补发 Error 更新 + 落 error 级 app_log(不带 panic payload,
/// 与 inbound.rs `im_turn_panic_fallback` 同约定);cancel(渠道关停
/// abort)只留节流 warn,不补发。
///
/// 返回的 `JoinHandle` 在收到 Finish / Interrupted / Error、channel
/// 关闭或兜底触发后完成;transport 单次投递失败被吞掉(记 app_log,
/// Finish 额外降级补发纯文本),不影响后续事件(2026-08-31 review
/// W2-2,此前是纯 `let _ =` 零留痕)。
pub fn spawn_writer(
    transport: Arc<dyn ChannelTransport>,
    chat_id: String,
    generation: u64,
    rx: UnboundedReceiver<SinkItem>,
    throttle: Duration,
) -> JoinHandle<()> {
    spawn_writer_with_grant_hook(transport, chat_id, generation, rx, throttle, None)
}

/// 启动 writer task（可选注入跨机授权卡片发送生命周期钩子）。
pub fn spawn_writer_with_grant_hook(
    transport: Arc<dyn ChannelTransport>,
    chat_id: String,
    generation: u64,
    rx: UnboundedReceiver<SinkItem>,
    throttle: Duration,
    grant_hook: Option<Arc<dyn RemoteGrantCardHook>>,
) -> JoinHandle<()> {
    let watchdog_transport = transport.clone();
    let watchdog_chat_id = chat_id.clone();
    let inner = tokio::spawn(writer_loop(
        transport, chat_id, generation, rx, throttle, grant_hook,
    ));
    tokio::spawn(async move {
        match inner.await {
            Ok(()) => {}
            Err(e) if e.is_cancelled() => {
                // 渠道关停 abort writer:不算故障,节流留痕即可。
                super::log_channel_warn(
                    "writer_cancelled",
                    "writer_cancelled",
                    serde_json::json!({
                        "chat_id": watchdog_chat_id,
                        "error": "writer task cancelled",
                    }),
                )
                .await;
            }
            Err(e) => {
                // panic:横幅已由默认 hook 打到 stderr;这里补 app_log
                // (Windows GUI 唯一留痕)+ 尽力补发一条 Error 收尾。
                eprintln!("[channel] writer task panicked (chat {watchdog_chat_id}): {e}");
                let _ = crate::app_log::io::append_line(
                    "channel",
                    "error",
                    serde_json::json!({
                        "event": "writer_panicked",
                        // clone:下面补发 Error 还要用 watchdog_chat_id。
                        "chat_id": watchdog_chat_id.clone(),
                    }),
                )
                .await;
                let _ = watchdog_transport
                    .send_update(
                        &watchdog_chat_id,
                        &TaggedUpdate::new(
                            generation,
                            OutboundUpdate::Error(WRITER_PANIC_TEXT.into()),
                        ),
                    )
                    .await;
            }
        }
    })
}

/// writer panic 时尽力补发的收尾文案(沿用 IM 出站中文默认先例,
/// 同 [`FINISH_FALLBACK_TEXT`] 头注释的理由)。
const WRITER_PANIC_TEXT: &str =
    "⚠️ 内部错误:本轮回复推送中断 —— 请打开 kaya 桌面端查看,或重新发送消息。";

/// 强制 Finish(10 分钟兜底)的文本标记(2026-09-05 review)。
const FORCED_TIMEOUT_MARK: &str = "(超时截断)";

/// writer 本体:节流合并 + 直发 + 兜底(见 [`spawn_writer`] 头注释)。
/// 拆成独立函数让外层包 watchdog(supervision)层。
async fn writer_loop(
    transport: Arc<dyn ChannelTransport>,
    chat_id: String,
    generation: u64,
    mut rx: UnboundedReceiver<SinkItem>,
    throttle: Duration,
    grant_hook: Option<Arc<dyn RemoteGrantCardHook>>,
) {
    let mut pending = String::new();
    // 累计全部 TextDelta —— 兜底强制 Finish 的载荷来源(sink 只在
    // 正常 Finish 路径携带全文,超时路径拿不到)。
    let mut full_text = String::new();
    let mut last_flush: Option<tokio::time::Instant> = None;
    // 每次投递都包上本 turn 的代次(见 spawn_writer 头注释)。
    let tag = |update: OutboundUpdate| TaggedUpdate::new(generation, update);
    // 投递失败落 app_log 的去重器(W2-2a):每个 writer 实例独立
    // (一个 turn 一张),同文本错误在本 turn 内只记第一行。
    let mut err_log = super::ConnErrorLog::default();

    let result = tokio::time::timeout(FORCED_FINISH_AFTER, async {
        loop {
            // 有待刷新内容时按节流窗口等待,否则阻塞等下一条。
            let flush_deadline = match (pending.is_empty(), last_flush) {
                (false, Some(t)) => t + throttle,
                (false, None) => tokio::time::Instant::now(),
                (true, _) => tokio::time::Instant::now() + FORCED_FINISH_AFTER,
            };
            tokio::select! {
                item = rx.recv() => {
                    let Some(SinkItem { update, remote_grant_meta }) = item else {
                        // channel 关闭(2026-09-05 review):sink 全部 drop
                        // 而未发终态(正常路径到不了 —— ChatFinished 恒先
                        // 于 sender drop;防御性兜底):先把 pending 半截
                        // 正文尽力刷出去,再留一行 app_log 后退出。
                        if !pending.is_empty() {
                            let chunk = std::mem::take(&mut pending);
                            if let Err(e) = transport.send_update(&chat_id, &tag(OutboundUpdate::Delta(chunk))).await {
                                note_delivery_failure(&mut err_log, &chat_id, "delta", &e).await;
                            }
                        }
                        super::log_channel_warn(
                            "writer_channel_closed",
                            "writer_channel_closed",
                            serde_json::json!({
                                // as_str 借用不 move:本路径 break 后
                                // chat_id 仍属活值(借用检查跨路径)。
                                "chat_id": chat_id.as_str(),
                                "error": "rx 在终态更新前关闭,writer 退出",
                            }),
                        )
                        .await;
                        break;
                    };
                    match update {
                        OutboundUpdate::Delta(d) => {
                            pending.push_str(&d);
                            full_text.push_str(&d);
                            if last_flush.is_none_or(|t| t.elapsed() >= throttle) {
                                let chunk = std::mem::take(&mut pending);
                                if let Err(e) = transport.send_update(&chat_id, &tag(OutboundUpdate::Delta(chunk))).await {
                                    note_delivery_failure(&mut err_log, &chat_id, "delta", &e).await;
                                }
                                last_flush = Some(tokio::time::Instant::now());
                            }
                        }
                        OutboundUpdate::Finish(_) | OutboundUpdate::Interrupted(_) => {
                            // 终态载荷是累计全文,pending 不必再单独刷。
                            // W2-2b:Finish 失败降级补发纯文本(用户至少
                            // 知道回复已生成),补发失败只记日志。
                            // Interrupted 同 Finish 处理(2026-09-05):
                            // 也是终态,载荷也是累计全文。
                            if let Err(e) = transport.send_update(&chat_id, &tag(update)).await {
                                note_delivery_failure(&mut err_log, &chat_id, "finish", &e).await;
                                finish_fallback_push(&transport, &chat_id, &mut err_log).await;
                            }
                            break;
                        }
                        OutboundUpdate::GrantRequest {
                            title,
                            detail,
                            fingerprint,
                        } => {
                            if let (Some(hook), Some(meta)) = (&grant_hook, &remote_grant_meta) {
                                hook.on_sending(&chat_id, meta);
                            }
                            match transport
                                .send_grant_card(&chat_id, generation, &title, &detail, &fingerprint)
                                .await
                            {
                                Ok(Some(message_id)) => {
                                    if let (Some(hook), Some(meta)) =
                                        (&grant_hook, &remote_grant_meta)
                                    {
                                        hook.on_sent(&chat_id, meta, message_id);
                                    }
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    if let (Some(hook), Some(meta)) =
                                        (&grant_hook, &remote_grant_meta)
                                    {
                                        hook.on_send_failed(&chat_id, meta);
                                    }
                                    note_delivery_failure(&mut err_log, &chat_id, "grant_request", &e)
                                        .await;
                                }
                            }
                        }
                        OutboundUpdate::Start => {
                            // 普通桌面镜像在提交后排入 Start。建卡失败只记原诊断，
                            // 继续投递不依赖卡片的用户回显和授权请求。
                            if let Err(e) = transport.send_update(&chat_id, &tag(update)).await {
                                eprintln!("[channel] mirror sink Start failed: {e}");
                                super::log_channel_warn(
                                    "mirror_sink_start_failed",
                                    "mirror_sink_start_failed",
                                    serde_json::json!({ "chat_id": chat_id, "error": e }),
                                ).await;
                            }
                        }
                        other => {
                            // ToolStatus / UserEcho / Error /
                            // ErrorNoDetail 直发(UserEcho 与
                            // ToolStatus 同款:不合并、继续 loop)。
                            if matches!(other, OutboundUpdate::Error(_) | OutboundUpdate::ErrorNoDetail) {
                                // 2026-09-05 review:Error 收尾前先把
                                // pending 半截正文尽力刷出去 —— 此前
                                // Error 直接覆盖,pending 永久丢失。
                                // ErrorNoDetail 同属终态(review round-4
                                // I-5),同款 flush + break。
                                if !pending.is_empty() {
                                    let chunk = std::mem::take(&mut pending);
                                    if let Err(e) = transport.send_update(&chat_id, &tag(OutboundUpdate::Delta(chunk))).await {
                                        note_delivery_failure(&mut err_log, &chat_id, "delta", &e).await;
                                    }
                                }
                                if let Err(e) = transport.send_update(&chat_id, &tag(other)).await {
                                    note_delivery_failure(&mut err_log, &chat_id, "error", &e).await;
                                }
                                break;
                            }
                            if let Err(e) = transport.send_update(&chat_id, &tag(other)).await {
                                note_delivery_failure(&mut err_log, &chat_id, "other", &e).await;
                            }
                        }
                    }
                }
                _ = tokio::time::sleep_until(flush_deadline), if !pending.is_empty() => {
                    let chunk = std::mem::take(&mut pending);
                    if let Err(e) = transport.send_update(&chat_id, &tag(OutboundUpdate::Delta(chunk))).await {
                        note_delivery_failure(&mut err_log, &chat_id, "delta", &e).await;
                    }
                    last_flush = Some(tokio::time::Instant::now());
                }
            }
        }
    })
    .await;

    // 超时兜底:把没刷完的增量补发,再强制 Finish 收尾。
    // W2-2c:与正常路径同款的失败处理(记 app_log + Finish 降级补发)。
    // 2026-09-05 review:兜底触发写 warn 级 app_log(此前零留痕,
    // 「消息 10 分钟后突然收尾」完全无法排查);强制 Finish 的文本
    // 加「(超时截断)」标记,空全文时也有收尾信号(占位卡不再
    // 永久停在「思考中…」)。
    if result.is_err() {
        // error 文本带 chat_id:节流键(观测点|渠道|错误文本)因此按
        // chat 区分 —— 多 chat 并发兜底互不吞(同 chat 60s 仍去重)。
        super::log_channel_warn(
            "writer_forced_finish",
            "writer_forced_finish",
            serde_json::json!({
                // as_str 借用不 move:下面 pending 补刷 / 强制 Finish
                // 还要用 chat_id。
                "chat_id": chat_id.as_str(),
                "error": format!("{}s 无终态更新,强制收尾 (chat {chat_id})", FORCED_FINISH_AFTER.as_secs()),
            }),
        )
        .await;
        if !pending.is_empty() {
            let chunk = std::mem::take(&mut pending);
            if let Err(e) = transport
                .send_update(&chat_id, &tag(OutboundUpdate::Delta(chunk)))
                .await
            {
                note_delivery_failure(&mut err_log, &chat_id, "delta", &e).await;
            }
        }
        let forced = if full_text.is_empty() {
            FORCED_TIMEOUT_MARK.to_string()
        } else {
            format!("{full_text}\n\n{FORCED_TIMEOUT_MARK}")
        };
        if let Err(e) = transport
            .send_update(&chat_id, &tag(OutboundUpdate::Finish(forced)))
            .await
        {
            note_delivery_failure(&mut err_log, &chat_id, "finish", &e).await;
            finish_fallback_push(&transport, &chat_id, &mut err_log).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use async_trait::async_trait;

    use super::*;

    /// 测试替身:记录 (chat_id, generation, update) 序列,仿照
    /// `RecordingSink` 的 Mutex<Vec> 思路。
    #[derive(Default)]
    struct FakeTransport {
        records: StdMutex<Vec<(String, TaggedUpdate)>>,
    }

    impl FakeTransport {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn snapshot(&self) -> Vec<(String, TaggedUpdate)> {
            self.records.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ChannelTransport for FakeTransport {
        async fn send_update(&self, chat_id: &str, update: &TaggedUpdate) -> Result<(), String> {
            self.records
                .lock()
                .unwrap()
                .push((chat_id.to_string(), update.clone()));
            Ok(())
        }

        async fn push_text(&self, _chat_id: &str, _text: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// 构造一对 (sink, writer handle),chat_id 固定 "chat-1",代次取
    /// [`super::super::outbound::next_generation`] 的真实分配。
    fn setup(
        throttle: Duration,
    ) -> (
        Arc<ChannelEventSink>,
        JoinHandle<()>,
        Arc<FakeTransport>,
        u64,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let transport = FakeTransport::new();
        let sink = ChannelEventSink::new(tx);
        let generation = super::super::outbound::next_generation();
        let handle = spawn_writer(transport.clone(), "chat-1".into(), generation, rx, throttle);
        (sink, handle, transport, generation)
    }

    fn text_delta(conv: &str, delta: &str) -> LlmEvent {
        LlmEvent::TextDelta {
            conversation_id: conv.into(),
            message_id: "m1".into(),
            delta: delta.into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        }
    }

    fn chat_finished(error: Option<String>) -> LlmEvent {
        LlmEvent::ChatFinished {
            conversation_id: "c1".into(),
            finish_reason: "stop".into(),
            error,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        }
    }

    /// aborted 收尾(signal-prev / 渠道 stop 取消旧 turn 的产物)。
    fn chat_finished_aborted() -> LlmEvent {
        LlmEvent::ChatFinished {
            conversation_id: "c1".into(),
            finish_reason: "aborted".into(),
            error: None,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        }
    }

    /// TextDelta×5 快速连发(间隔 < 节流间隔)应被合并:writer 只
    /// flush ≤2 次(Delta 首刷 + 可能的尾刷);Finish 带累计全文;
    /// 每条投递都携带本 turn 的代次(F1)。
    #[tokio::test]
    async fn deltas_are_throttled_and_finish_carries_full_text() {
        let throttle = Duration::from_millis(50);
        let (sink, handle, transport, generation) = setup(throttle);

        sink.emit(text_delta("c1", "你"));
        sink.emit(text_delta("c1", "好"));
        sink.emit(text_delta("c1", ",世"));
        sink.emit(text_delta("c1", "界"));
        sink.emit(text_delta("c1", "!"));
        sink.emit(chat_finished(None));

        handle.await.unwrap();

        let records = transport.snapshot();
        let delta_count = records
            .iter()
            .filter(|(_, t)| matches!(t.update, OutboundUpdate::Delta(_)))
            .count();
        assert!(
            delta_count <= 2,
            "expected ≤2 throttled Delta flushes, got {delta_count}: {records:?}"
        );
        assert_eq!(
            records.last().map(|(_, t)| t.update.clone()),
            Some(OutboundUpdate::Finish("你好,世界!".into()))
        );
        // 所有推送都发往同一个 chat_id,且全部带同一代次。
        assert!(records.iter().all(|(id, _)| id == "chat-1"));
        assert!(
            records.iter().all(|(_, t)| t.generation == generation),
            "每条更新都必须带本 turn 代次 {generation}: {records:?}"
        );
    }

    /// ChatFinished{error:Some(msg)} 应直发 Error(msg),且不再发 Finish。
    #[tokio::test]
    async fn chat_finished_with_error_emits_error_not_finish() {
        let (sink, handle, transport, _gen) = setup(Duration::from_millis(10));

        sink.emit(text_delta("c1", "部分输出"));
        sink.emit(chat_finished(Some("boom".into())));

        handle.await.unwrap();

        let records = transport.snapshot();
        assert!(
            records
                .iter()
                .any(|(_, t)| matches!(t.update, OutboundUpdate::Error(ref e) if e == "boom")),
            "expected Error(\"boom\") in {records:?}"
        );
        assert!(
            !records
                .iter()
                .any(|(_, t)| matches!(t.update, OutboundUpdate::Finish(_))),
            "error path must not emit Finish: {records:?}"
        );
    }

    /// UserMessageCommitted → UserEcho(content)(2026-08-22 镜像对齐:
    /// 桌面用户输入镜像回显到 IM)。
    #[test]
    fn user_message_committed_maps_to_user_echo() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = ChannelEventSink::new(tx);
        sink.emit(LlmEvent::UserMessageCommitted {
            conversation_id: "c".into(),
            message_id: "m".into(),
            content: "帮我看下 tab".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            display_content: None,
            ts: 0,
        });
        let SinkItem { update, .. } = rx.try_recv().unwrap();
        assert_eq!(update, OutboundUpdate::UserEcho("帮我看下 tab".into()));
    }

    /// display_content(2026-10-07,IM 镜像降噪 ①):host 回合带一句话
    /// 摘要时 UserEcho 回显摘要而非完整指令;空白摘要回退 content 全文。
    #[test]
    fn user_message_committed_display_content_overrides_echo() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = ChannelEventSink::new(tx);
        sink.emit(LlmEvent::UserMessageCommitted {
            conversation_id: "c".into(),
            message_id: "m".into(),
            content: "[host] 完整机器指令全文,含纪律文案……".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            display_content: Some("Claude Code #1 在等待输入".into()),
            ts: 0,
        });
        let SinkItem { update, .. } = rx.try_recv().unwrap();
        assert_eq!(
            update,
            OutboundUpdate::UserEcho("Claude Code #1 在等待输入".into())
        );

        // 空白摘要(异常 client)→ 回退 content 全文,不回显空串。
        sink.emit(LlmEvent::UserMessageCommitted {
            conversation_id: "c".into(),
            message_id: "m".into(),
            content: "真实用户消息".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            display_content: Some("   ".into()),
            ts: 0,
        });
        let SinkItem { update, .. } = rx.try_recv().unwrap();
        assert_eq!(update, OutboundUpdate::UserEcho("真实用户消息".into()));
    }

    #[test]
    fn grant_events_map_to_grant_request() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = ChannelEventSink::new(tx);
        sink.emit(LlmEvent::TuiControlGrantRequested {
            conversation_id: "c1".into(),
            tab_id: "tab9".into(),
            agent_id: "kimi-code".into(),
            pid: 4242,
            ts: 0,
            grant_id: None,
            device_id: None,
            device_name: None,
            generation: None,
            preview: None,
        });
        let SinkItem { update, .. } = rx.try_recv().unwrap();
        match update {
            OutboundUpdate::GrantRequest {
                detail,
                fingerprint,
                ..
            } => {
                // 无标签表(空表):detail 的 tab 字段回退 id 前 8 位
                // (tab_display 语义;"tab9" 不足 8 位即全量)。
                assert!(detail.contains("tab=tab9"), "detail: {detail}");
                let v: serde_json::Value = serde_json::from_str(&fingerprint).unwrap();
                assert_eq!(v["t"], "tw");
                assert_eq!(v["tab"], "tab9");
                assert_eq!(v["pid"], 4242);
                // 2026-09-06(TTL):指纹必须带 iat 签发时刻(回调侧据
                // 此拒批旧卡片;缺 iat 的旧格式按过期处理)。
                assert!(
                    v["iat"].as_i64().is_some_and(|t| t > 0),
                    "指纹必须带 iat: {v}"
                );
            }
            other => panic!("expect GrantRequest, got {other:?}"),
        }
    }

    /// 2026-10-01(授权卡片可辨识标签):标签表有该 pane 的组合标签时,
    /// detail 的 tab 字段用标签(与桌面授权卡片同字节);指纹保留裸
    /// tab_id 不动(卡片回调按 paneId 路由 control_grant_respond)。
    #[test]
    fn grant_detail_uses_pushed_tab_label_fingerprint_keeps_raw_id() {
        let titles = new_shared_tab_titles();
        titles.write().insert(
            "eb6842e4-full-pane-id".into(),
            "Kimi Code #3 · example(example-project)".into(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = ChannelEventSink::with_tab_titles(tx, titles);
        sink.emit(LlmEvent::TuiControlGrantRequested {
            conversation_id: "c1".into(),
            tab_id: "eb6842e4-full-pane-id".into(),
            agent_id: "kimi-code".into(),
            pid: 4242,
            ts: 0,
            grant_id: None,
            device_id: None,
            device_name: None,
            generation: None,
            preview: None,
        });
        let SinkItem { update, .. } = rx.try_recv().unwrap();
        match update {
            OutboundUpdate::GrantRequest {
                detail,
                fingerprint,
                ..
            } => {
                assert_eq!(
                    detail,
                    "tab=Kimi Code #3 · example(example-project) agent=kimi-code pid=4242"
                );
                let v: serde_json::Value = serde_json::from_str(&fingerprint).unwrap();
                assert_eq!(v["tab"], "eb6842e4-full-pane-id", "指纹必须保留裸 tab_id");
            }
            other => panic!("expect GrantRequest, got {other:?}"),
        }
    }

    /// 长 paneId 且表里没有该 pane:回退 id 前 8 位(不是全量 UUID)。
    #[test]
    fn grant_detail_falls_back_to_id_prefix_for_unknown_tab() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = ChannelEventSink::new(tx);
        sink.emit(LlmEvent::TuiControlGrantRequested {
            conversation_id: "c1".into(),
            tab_id: "eb6842e4-full-pane-id".into(),
            agent_id: "kimi-code".into(),
            pid: 1,
            ts: 0,
            grant_id: None,
            device_id: None,
            device_name: None,
            generation: None,
            preview: None,
        });
        let SinkItem { update, .. } = rx.try_recv().unwrap();
        match update {
            OutboundUpdate::GrantRequest { detail, .. } => {
                assert!(detail.contains("tab=eb6842e4 "), "detail: {detail}");
                assert!(!detail.contains("full-pane-id"), "detail: {detail}");
            }
            other => panic!("expect GrantRequest, got {other:?}"),
        }
    }

    #[test]
    fn remote_grant_request_carries_device_name_and_callback_payload() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = ChannelEventSink::new(tx);
        sink.emit(LlmEvent::TuiControlGrantRequested {
            conversation_id: "c1".into(),
            tab_id: "pane-r1".into(),
            agent_id: "claude-code".into(),
            pid: 0,
            ts: 123,
            grant_id: Some("grant-9".into()),
            device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
            device_name: Some("Studio Mac".into()),
            generation: Some("gen-4".into()),
            preview: Some("cargo test".into()),
        });
        let SinkItem { update, .. } = rx.try_recv().unwrap();
        match update {
            OutboundUpdate::GrantRequest {
                title,
                detail,
                fingerprint,
            } => {
                assert_eq!(title, "tw");
                assert!(detail.contains("Studio Mac"), "detail: {detail}");
                assert!(
                    detail.contains("01ARZ3NDEKTSV4RRFFQ69G5FAB"),
                    "detail: {detail}"
                );
                assert!(detail.contains("cargo test"), "detail: {detail}");
                let v: serde_json::Value = serde_json::from_str(&fingerprint).unwrap();
                assert_eq!(v["grant_id"], "grant-9");
                assert_eq!(v["device_id"], "01ARZ3NDEKTSV4RRFFQ69G5FAB");
                assert_eq!(v["pane_id"], "pane-r1");
                assert_eq!(v["agent_id"], "claude-code");
                assert_eq!(v["generation"], "gen-4");
                assert!(v["iat"].as_i64().is_some_and(|t| t > 0));
            }
            other => panic!("expect GrantRequest, got {other:?}"),
        }
    }

    #[test]
    fn remote_grant_request_incomplete_or_invalid_fails_closed_without_local_downgrade() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = ChannelEventSink::new(tx);

        let cases = vec![
            // 部分远程字段（缺 device_id 与 generation）不得降级为本机卡片
            LlmEvent::TuiControlGrantRequested {
                conversation_id: "c1".into(),
                tab_id: "pane-r1".into(),
                agent_id: "claude-code".into(),
                pid: 0,
                ts: 123,
                grant_id: Some("grant-1".into()),
                device_id: None,
                device_name: None,
                generation: None,
                preview: None,
            },
            // 仅带 preview / device_name 时同样 fail-closed
            LlmEvent::TuiControlGrantRequested {
                conversation_id: "c1".into(),
                tab_id: "pane-r1".into(),
                agent_id: "claude-code".into(),
                pid: 0,
                ts: 123,
                grant_id: None,
                device_id: None,
                device_name: Some("Studio".into()),
                generation: None,
                preview: Some("hello".into()),
            },
            // 非法 tab_id / agent_id / generation
            LlmEvent::TuiControlGrantRequested {
                conversation_id: "c1".into(),
                tab_id: "../bad".into(),
                agent_id: "claude-code".into(),
                pid: 0,
                ts: 123,
                grant_id: Some("grant-1".into()),
                device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
                device_name: None,
                generation: Some("gen-1".into()),
                preview: None,
            },
            LlmEvent::TuiControlGrantRequested {
                conversation_id: "c1".into(),
                tab_id: "pane-r1".into(),
                agent_id: "antigravity-cli".into(),
                pid: 0,
                ts: 123,
                grant_id: Some("grant-1".into()),
                device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
                device_name: None,
                generation: Some("gen-1".into()),
                preview: None,
            },
            LlmEvent::TuiControlGrantRequested {
                conversation_id: "c1".into(),
                tab_id: "pane-r1".into(),
                agent_id: "claude-code".into(),
                pid: 0,
                ts: 123,
                grant_id: Some("grant-1".into()),
                device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
                device_name: None,
                generation: Some("gen 1".into()),
                preview: None,
            },
        ];

        for ev in cases {
            sink.emit(ev);
            assert!(
                rx.try_recv().is_err(),
                "invalid or partial remote grant event must fail closed"
            );
        }
    }

    #[test]
    fn remote_grant_request_sanitizes_device_name_and_preview() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = ChannelEventSink::new(tx);
        let long_preview = format!("line1\nline2\u{202E}bidi\x07 {}", "a".repeat(250));
        sink.emit(LlmEvent::TuiControlGrantRequested {
            conversation_id: "c1".into(),
            tab_id: "pane-r1".into(),
            agent_id: "claude-code".into(),
            pid: 0,
            ts: 123,
            grant_id: Some("grant-9".into()),
            device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
            device_name: Some("Dev\u{202E}\n\x1bBox".into()),
            generation: Some("gen-4".into()),
            preview: Some(long_preview),
        });
        let SinkItem { update, .. } = rx.try_recv().unwrap();
        match update {
            OutboundUpdate::GrantRequest { detail, .. } => {
                assert!(detail.contains("device=Dev Box"), "detail: {detail}");
                assert!(!detail.contains('\u{202E}'), "detail: {detail}");
                assert!(!detail.contains('\n'), "detail: {detail}");
                assert!(!detail.contains('\x07'), "detail: {detail}");
                assert!(!detail.contains('\x1b'), "detail: {detail}");
                assert!(detail.contains("line1 line2bidi"), "detail: {detail}");
                assert!(detail.ends_with("..."), "detail: {detail}");
                let preview_part = detail.split("preview=").nth(1).unwrap();
                assert!(preview_part.chars().count() <= 200);
            }
            other => panic!("expect GrantRequest, got {other:?}"),
        }
    }

    #[test]
    fn remote_grant_request_strict_scrubs_device_name_secrets_and_pii() {
        let email = "alice@example.com";
        let phone = "13812345678";
        let gh_token = "ghp_1234567890abcdef1234567890abcdef1234";

        // 正向基线：确保注入的敏感样本在 Strict 下确实触发脱敏（防测试空转）。
        let base = crate::llm::scrub::scrub_text(
            &format!("{email} {phone} {gh_token}"),
            crate::llm::scrub::ScrubLevel::Strict,
        );
        assert!(base.text.contains("[REDACTED:email]"), "{}", base.text);
        assert!(base.text.contains("[REDACTED:phone-cn]"), "{}", base.text);
        assert!(!base.text.contains(gh_token), "{}", base.text);

        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let emit_with_name = |dev_name: Option<&str>| -> String {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let sink = ChannelEventSink::new(tx);
            sink.emit(LlmEvent::TuiControlGrantRequested {
                conversation_id: "c1".into(),
                tab_id: "pane-r1".into(),
                agent_id: "claude-code".into(),
                pid: 0,
                ts: 123,
                grant_id: Some("grant-9".into()),
                device_id: Some(dev_id.into()),
                device_name: dev_name.map(str::to_string),
                generation: Some("gen-4".into()),
                preview: Some("cargo test".into()),
            });
            match rx.try_recv().unwrap().update {
                OutboundUpdate::GrantRequest { detail, .. } => detail,
                other => panic!("expect GrantRequest, got {other:?}"),
            }
        };

        // 1) 直接携带邮箱、手机号、GitHub token 的 device_name 必须全部 Strict 脱敏
        let detail = emit_with_name(Some(&format!("Mac {email} {phone} {gh_token}")));
        assert!(!detail.contains(email), "detail: {detail}");
        assert!(!detail.contains(phone), "detail: {detail}");
        assert!(!detail.contains(gh_token), "detail: {detail}");
        assert!(!detail.contains("ghp_"), "detail: {detail}");
        assert!(detail.contains("[REDACTED:email]"), "detail: {detail}");
        assert!(detail.contains("[REDACTED:phone-cn]"), "detail: {detail}");

        // 2) 超过 128 字符的 device_name 必须先脱敏再截断，尾部 secret 不得因截断漏出
        let long_name = format!("{} {email} {gh_token}", "d".repeat(120));
        let long_detail = emit_with_name(Some(&long_name));
        assert!(!long_detail.contains(email), "long_detail: {long_detail}");
        assert!(
            !long_detail.contains(gh_token) && !long_detail.contains("ghp_"),
            "long_detail: {long_detail}"
        );

        // 3) 插入零宽/bidi 混淆字符的 secret 在折行清洗后同样不得以明文拼回
        let obfuscated =
            "alice\u{200B}@example.com 138\u{200B}12345678 ghp_\u{202E}1234567890abcdef1234567890abcdef1234";
        let obf_detail = emit_with_name(Some(obfuscated));
        assert!(!obf_detail.contains(email), "obf_detail: {obf_detail}");
        assert!(!obf_detail.contains(phone), "obf_detail: {obf_detail}");
        assert!(
            !obf_detail.contains(gh_token) && !obf_detail.contains("ghp_"),
            "obf_detail: {obf_detail}"
        );

        // 4) 清洗后为空时回落到 device_id
        let blank_detail = emit_with_name(Some("\u{202E}\n\x07  "));
        assert!(
            blank_detail.contains(&format!("device={dev_id} ({dev_id})")),
            "blank_detail: {blank_detail}"
        );
    }

    #[test]
    fn remote_grant_request_never_reads_colliding_local_tab_titles() {
        let tab_titles = new_shared_tab_titles();
        tab_titles.write().insert(
            "pane-r1".into(),
            "LOCAL-TAB alice@example.com 13812345678 ghp_1234567890abcdef1234567890abcdef1234 \u{202E}secret".into(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = ChannelEventSink::with_tab_titles(tx, tab_titles);
        sink.emit(LlmEvent::TuiControlGrantRequested {
            conversation_id: "c1".into(),
            tab_id: "pane-r1".into(),
            agent_id: "claude-code".into(),
            pid: 0,
            ts: 123,
            grant_id: Some("grant-r1".into()),
            device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
            device_name: Some("Remote Mac".into()),
            generation: Some("gen-4".into()),
            preview: Some("cargo test".into()),
        });
        let SinkItem { update, .. } = rx.try_recv().unwrap();
        match update {
            OutboundUpdate::GrantRequest {
                title,
                detail,
                fingerprint,
            } => {
                assert_eq!(title, "tw");
                for forbidden in [
                    "LOCAL-TAB",
                    "alice@example.com",
                    "13812345678",
                    "ghp_",
                    "\u{202E}",
                    "secret",
                ] {
                    assert!(
                        !detail.contains(forbidden),
                        "远程授权卡绝不得泄漏碰撞的本机 tab 标题内容 {forbidden:?}: {detail}"
                    );
                }
                assert!(detail.contains("tab=pane-r1"), "detail: {detail}");
                let fp: serde_json::Value = serde_json::from_str(&fingerprint).unwrap();
                assert_eq!(fp["pane_id"], "pane-r1");
            }
            other => panic!("expect GrantRequest, got {other:?}"),
        }
    }

    /// AgentConfigEditRequested → GrantRequest(title="ce",指纹含
    /// conv/agent/path/keys,**keys 只有键名没有值**——值可能含密钥)。
    #[test]
    fn config_edit_requested_maps_to_grant_request() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = ChannelEventSink::new(tx);
        sink.emit(LlmEvent::AgentConfigEditRequested {
            conversation_id: "c2".into(),
            agent_id: "claude-code".into(),
            path: "/home/u/.claude/settings.json".into(),
            keys: vec!["env".into(), "model".into()],
            ts: 0,
        });
        let SinkItem { update, .. } = rx.try_recv().unwrap();
        match update {
            OutboundUpdate::GrantRequest {
                title,
                detail,
                fingerprint,
            } => {
                assert_eq!(title, "ce");
                assert!(detail.contains("/home/u/.claude/settings.json"));
                let v: serde_json::Value = serde_json::from_str(&fingerprint).unwrap();
                assert_eq!(v["t"], "ce");
                assert_eq!(v["conv"], "c2");
                assert_eq!(v["agent"], "claude-code");
                assert_eq!(v["path"], "/home/u/.claude/settings.json");
                assert_eq!(v["keys"], serde_json::json!(["env", "model"]));
                // 2026-09-06(TTL):ce 指纹同样带 iat。
                assert!(
                    v["iat"].as_i64().is_some_and(|t| t > 0),
                    "ce 指纹必须带 iat: {v}"
                );
            }
            other => panic!("expect GrantRequest, got {other:?}"),
        }
    }

    fn tool_started(id: &str, name: &str) -> LlmEvent {
        LlmEvent::ToolCallStarted {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            tool_call_id: id.into(),
            name: name.into(),
            args: serde_json::json!({}),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        }
    }

    fn tool_completed(
        id: &str,
        error: Option<crate::llm::events::ToolErrorInfo>,
        stage: &str,
    ) -> LlmEvent {
        LlmEvent::ToolCallCompleted {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            tool_call_id: id.into(),
            result: None,
            error,
            stage: stage.into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        }
    }

    fn tool_error() -> crate::llm::events::ToolErrorInfo {
        crate::llm::events::ToolErrorInfo {
            code: "denied".into(),
            message: "x".into(),
            is_permanent: true,
        }
    }

    fn tool_statuses(records: &[(String, TaggedUpdate)]) -> Vec<String> {
        records
            .iter()
            .filter_map(|(_, t)| match &t.update {
                OutboundUpdate::ToolStatus(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    /// 2026-09-11 用户反馈:工具调用开始不再上屏(旧行为每条
    /// 「🔧 name」独立消息,最多 12 条堆在答案卡片下方)。
    #[tokio::test]
    async fn tool_call_started_emits_no_status() {
        let (sink, handle, transport, _gen) = setup(Duration::from_millis(10));

        sink.emit(tool_started("tc1", "run_shell"));
        sink.emit(chat_finished(None));

        handle.await.unwrap();

        let statuses = tool_statuses(&transport.snapshot());
        assert!(statuses.is_empty(), "started must be silent: {statuses:?}");
    }

    /// 失败/被拦截的完成 → 一行「⚠️ {name} {短语}」;名字经
    /// started 登记回填(ToolCallCompleted 事件本身不带 name)。
    #[tokio::test]
    async fn failed_tool_call_maps_to_warning_status() {
        let (sink, handle, transport, _gen) = setup(Duration::from_millis(10));

        sink.emit(tool_started("tc1", "run_shell"));
        sink.emit(tool_completed(
            "tc1",
            Some(crate::llm::events::ToolErrorInfo {
                code: "denied".into(),
                message: "command not allowed".into(),
                is_permanent: true,
            }),
            "policy",
        ));
        sink.emit(tool_started("tc2", "terminal_read"));
        sink.emit(tool_completed(
            "tc2",
            Some(crate::llm::events::ToolErrorInfo {
                code: "run_shell_error".into(),
                message: "boom".into(),
                is_permanent: false,
            }),
            "exec",
        ));
        sink.emit(chat_finished(None));

        handle.await.unwrap();

        let statuses = tool_statuses(&transport.snapshot());
        assert_eq!(
            statuses,
            vec![
                "⚠️ run_shell 被安全策略拦截".to_string(),
                "⚠️ terminal_read 执行失败".to_string(),
            ],
            "failed/denied completions must surface one line each"
        );
    }

    /// stage→短语全映射 + 「未见到 started」的兜底名(2026-09-11
    /// review 补测:此前只覆盖 policy/exec 两档)。
    #[tokio::test]
    async fn tool_failure_phrases_and_fallback_name() {
        let cases = [
            ("policy", "被安全策略拦截"),
            ("safety", "被安全策略拦截"),
            ("denied", "被安全策略拦截"),
            ("timeout", "执行超时"),
            ("invalid_args", "参数无效"),
            ("not_found", "工具不存在"),
            ("target_not_found", "目标不存在(可能已关闭)"),
            ("tavily_rate_limit", "请求过于频繁"),
            ("future_stage", "执行失败"),
        ];
        for (i, (stage, phrase)) in cases.iter().enumerate() {
            let (sink, handle, transport, _gen) = setup(Duration::from_millis(10));
            let id = format!("tc{i}");
            sink.emit(tool_started(&id, "run_shell"));
            sink.emit(tool_completed(&id, Some(tool_error()), stage));
            sink.emit(chat_finished(None));
            handle.await.unwrap();
            assert_eq!(
                tool_statuses(&transport.snapshot()),
                vec![format!("⚠️ run_shell {phrase}")],
                "stage {stage} must map to {phrase}"
            );
        }
        // started 事件缺失(ToolCallStarted 丢了):名字兜底「工具」,
        // 仍是失败提示且不 panic。
        let (sink, handle, transport, _gen) = setup(Duration::from_millis(10));
        sink.emit(tool_completed("orphan", Some(tool_error()), "timeout"));
        sink.emit(chat_finished(None));
        handle.await.unwrap();
        assert_eq!(
            tool_statuses(&transport.snapshot()),
            vec!["⚠️ 工具 执行超时"],
            "missing started event must fall back to a generic name"
        );
    }

    /// 成功完成静默;stage="aborted"(用户停止 / 被新消息取代)也静默
    /// —— 整轮已有 Interrupted 收尾,单条工具提示是纯噪音。
    #[tokio::test]
    async fn successful_and_aborted_completions_are_silent() {
        let (sink, handle, transport, _gen) = setup(Duration::from_millis(10));

        sink.emit(tool_started("tc1", "run_shell"));
        sink.emit(tool_completed("tc1", None, "exec"));
        sink.emit(tool_started("tc2", "terminal_read"));
        sink.emit(tool_completed(
            "tc2",
            Some(crate::llm::events::ToolErrorInfo {
                code: "aborted".into(),
                message: "aborted".into(),
                is_permanent: false,
            }),
            "aborted",
        ));
        sink.emit(chat_finished(None));

        handle.await.unwrap();

        let statuses = tool_statuses(&transport.snapshot());
        assert!(
            statuses.is_empty(),
            "success/abort must be silent: {statuses:?}"
        );
    }

    /// 10 分钟兜底:一直收不到 Finish 时,writer 到点强制发送
    /// Finish(累计全文 + 「(超时截断)」标记,2026-09-05 review)
    /// 收尾,并落一行 warn 级 app_log(此前零留痕)。
    /// 用 tokio paused time 秒级验证。
    /// 注:真实生产路径下该兜底由 FORCED_FINISH_AFTER(600s)触发,
    /// 这里通过 start_paused 让虚拟时钟直接跳过去。
    // HOME_ENV_LOCK 跨 await 持有是刻意的:串行化 process-global 的
    // set_var(HOME 重定向),防并行测试互踩。兜底触发会落 app_log,
    // 必须重定向 HOME 到 tempdir。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(start_paused = true)]
    async fn forced_finish_after_timeout() {
        let _lock = HOME_ENV_LOCK.lock();
        let home = HomeGuard::new();
        let (sink, handle, transport, _gen) = setup(Duration::from_millis(10));

        sink.emit(text_delta("c1", "半截"));
        // 不喂 ChatFinished —— 等 10 分钟兜底接管。

        let _ = handle.await;

        let records = transport.snapshot();
        assert_eq!(
            records.last().map(|(_, t)| t.update.clone()),
            Some(OutboundUpdate::Finish("半截\n\n(超时截断)".into())),
            "timeout must force a Finish carrying the full text + 超时标记: {records:?}"
        );
        // 兜底触发有 warn 级留痕(2026-09-05 review)。
        assert!(
            home.app_log_content().contains("writer_forced_finish"),
            "兜底必须落 app_log"
        );
    }

    /// 2026-09-05 review:aborted 的 ChatFinished 映射成 Interrupted
    /// (累计全文),不是普通 Finish —— transport 据此把卡片收尾成
    /// 「已中断」语义。
    #[tokio::test]
    async fn aborted_chat_finished_maps_to_interrupted() {
        let (sink, handle, transport, _gen) = setup(Duration::from_millis(10));

        sink.emit(text_delta("c1", "半截回答"));
        sink.emit(chat_finished_aborted());

        handle.await.unwrap();

        let records = transport.snapshot();
        assert_eq!(
            records.last().map(|(_, t)| t.update.clone()),
            Some(OutboundUpdate::Interrupted("半截回答".into())),
            "aborted 必须出站 Interrupted(累计全文): {records:?}"
        );
        assert!(
            !records
                .iter()
                .any(|(_, t)| matches!(t.update, OutboundUpdate::Finish(_))),
            "aborted 不得发普通 Finish: {records:?}"
        );
    }

    /// 2026-09-07(review round-4 H-2):ChatFinished{finish_reason:"error",
    /// error:None}(provider SSE 无细节报错,kaya-core agent.rs)此前落进
    /// error:None 分支按普通 Finish 收尾 —— 与 aborted 同款「假装正常
    /// 完成」误标(2026-09-05 review 已为 aborted 修过同类)。必须与
    /// error:Some 同语义出站 Error(占位文案,无详情可展示)。
    #[tokio::test]
    async fn error_chat_finished_without_detail_maps_to_error_not_finish() {
        let (sink, handle, transport, _gen) = setup(Duration::from_millis(10));

        sink.emit(text_delta("c1", "半截回答"));
        sink.emit(LlmEvent::ChatFinished {
            conversation_id: "c1".into(),
            finish_reason: "error".into(),
            error: None,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });

        handle.await.unwrap();

        let records = transport.snapshot();
        let last = records.last().map(|(_, t)| t.update.clone());
        // review round-4 I-5:无详情是语义态,不是详情字符串 —— 出站
        // ErrorNoDetail 语义变体,locale 文案由 transport 渲染(与
        // Interrupted / interrupted_marker 同一惯例);sink 不拼用户可见
        // 字符串(WRITER_PANIC_TEXT 的中文默认先例只适用于 writer 应急
        // 兜底,不适用于正常通道)。
        assert!(
            matches!(last, Some(OutboundUpdate::ErrorNoDetail)),
            "error:None + finish_reason=error 必须出站 ErrorNoDetail: {records:?}"
        );
        assert!(
            !records
                .iter()
                .any(|(_, t)| matches!(t.update, OutboundUpdate::Finish(_))),
            "不得发普通 Finish: {records:?}"
        );
    }

    /// 2026-09-05 review:ChatFinished.warnings 非空时以一行「⚠️ …」
    /// 附在 Finish 文本尾部(此前静默丢弃);Error 路径同样附加。
    #[tokio::test]
    async fn chat_finished_warnings_are_appended_not_dropped() {
        let (sink, handle, transport, _gen) = setup(Duration::from_millis(10));
        sink.emit(text_delta("c1", "正文"));
        sink.emit(LlmEvent::ChatFinished {
            conversation_id: "c1".into(),
            finish_reason: "stop".into(),
            error: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            warnings: Some(vec!["模型声称查了 Tavily".into()]),
            ts: 0,
        });
        handle.await.unwrap();
        let records = transport.snapshot();
        assert_eq!(
            records.last().map(|(_, t)| t.update.clone()),
            Some(OutboundUpdate::Finish(
                "正文\n\n⚠️ 模型声称查了 Tavily".into()
            )),
            "warnings 必须附在 Finish 尾部: {records:?}"
        );

        // Error 路径:warnings 附在错误文本尾部。
        let (sink, handle, transport, _gen) = setup(Duration::from_millis(10));
        sink.emit(LlmEvent::ChatFinished {
            conversation_id: "c1".into(),
            finish_reason: "error".into(),
            error: Some("boom".into()),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            warnings: Some(vec!["w1".into()]),
            ts: 0,
        });
        handle.await.unwrap();
        let records = transport.snapshot();
        assert_eq!(
            records.last().map(|(_, t)| t.update.clone()),
            Some(OutboundUpdate::Error("boom\n\n⚠️ w1".into())),
            "warnings 必须附在 Error 尾部: {records:?}"
        );
    }

    /// 2026-09-05 review:Error 收尾前先把 pending 半截正文刷出去
    /// (此前 Error 直接覆盖,pending 永久丢失 —— 用户连「写了一半」
    /// 都看不到)。两条 Delta:首条立即刷(首刷不等节流),第二条
    /// 进 pending(节流窗口 600s 未到),Error 触发 pending 补刷。
    #[tokio::test]
    async fn error_flushes_pending_partial_text_first() {
        let (sink, handle, transport, _gen) = setup(Duration::from_secs(600));
        sink.emit(text_delta("c1", "半截正文"));
        sink.emit(text_delta("c1", "之二"));
        sink.emit(chat_finished(Some("boom".into())));
        handle.await.unwrap();

        let records = transport.snapshot();
        let pending_delta_pos = records
            .iter()
            .position(|(_, t)| matches!(&t.update, OutboundUpdate::Delta(d) if d == "之二"))
            .expect("Error 前必须把 pending 的第二条 Delta 刷出去");
        let error_pos = records
            .iter()
            .position(|(_, t)| matches!(&t.update, OutboundUpdate::Error(e) if e == "boom"))
            .expect("必须有 Error");
        assert!(
            pending_delta_pos < error_pos,
            "pending Delta 必须先于 Error 出站: {records:?}"
        );
    }

    // ── 2026-08-31 review W2-2:投递失败的留痕 + Finish 降级补发 ──────

    // app_log 断言需要把 HOME 切到 tempdir(append_line 写
    // ~/.kaya/logs);与 history/io.rs 的 HomeGuard 同款,锁用跨模块
    // 共享的 HOME_ENV_LOCK(process-global set_var 串行化)。
    use crate::history::io::HOME_ENV_LOCK;

    /// 测试用 HOME 重定向守卫(history/io.rs::tests 的本地拷贝先例)。
    struct HomeGuard {
        previous: Option<String>,
        previous_userprofile: Option<String>,
        tmp: std::path::PathBuf,
    }

    impl HomeGuard {
        fn new() -> Self {
            let tmp = std::env::temp_dir().join(format!("kaya-sink-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&tmp).unwrap();
            let previous = std::env::var("HOME").ok();
            let previous_userprofile = std::env::var("USERPROFILE").ok();
            // Windows 上 get_home_dir 是 USERPROFILE 优先,双钉。
            std::env::set_var("HOME", &tmp);
            std::env::set_var("USERPROFILE", &tmp);
            Self {
                previous,
                previous_userprofile,
                tmp,
            }
        }

        /// 经统一入口读当前测试 HOME 分区的 app_log 内容(供断言)。
        fn app_log_content(&self) -> String {
            let dir = crate::app_log::io::app_log_dir();
            std::fs::read_dir(&dir)
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default()
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match &self.previous_userprofile {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
            let _ = std::fs::remove_dir_all(&self.tmp);
        }
    }

    /// 永远失败的 transport:send_update 全 Err,push_text 记账(断言
    /// Finish 降级补发用)。
    #[derive(Default)]
    struct FailingTransport {
        pushes: StdMutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl ChannelTransport for FailingTransport {
        async fn send_update(&self, _chat_id: &str, _update: &TaggedUpdate) -> Result<(), String> {
            Err("mock 网络不可达".into())
        }

        async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
            self.pushes
                .lock()
                .unwrap()
                .push((chat_id.to_string(), text.to_string()));
            Ok(())
        }
    }

    /// W2-2a/b 正常路径:Delta 失败记 app_log(去重后只记第一行);
    /// Finish 失败除记日志外,降级补发一条纯文本提示。
    // HOME_ENV_LOCK 跨 await 持有是刻意的:串行化 process-global 的
    // set_var(HOME 重定向),防并行测试互踩。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn delivery_failure_logs_and_finish_falls_back_to_push_text() {
        let _lock = HOME_ENV_LOCK.lock();
        let home = HomeGuard::new();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let transport = Arc::new(FailingTransport::default());
        let sink = ChannelEventSink::new(tx);
        let generation = super::super::outbound::next_generation();
        let handle = spawn_writer(
            transport.clone(),
            "chat-1".into(),
            generation,
            rx,
            Duration::from_millis(10),
        );

        sink.emit(text_delta("c1", "你好"));
        sink.emit(chat_finished(None));
        handle.await.unwrap();

        // Finish 失败 → 恰好一条降级纯文本(带提示文案)。
        let pushes = transport.pushes.lock().unwrap().clone();
        assert_eq!(pushes.len(), 1, "Finish 失败应恰好补发一条: {pushes:?}");
        assert_eq!(pushes[0].0, "chat-1");
        assert!(
            pushes[0].1.contains("卡片更新失败"),
            "补发文案应说明卡片更新失败: {}",
            pushes[0].1
        );

        // app_log 留痕:同文本错误去重后只记第一行(Delta 失败与
        // Finish 失败同文本 → 合计 1 行 outbound_delivery_failed)。
        let log = home.app_log_content();
        let hits = log.matches("outbound_delivery_failed").count();
        assert_eq!(hits, 1, "同文本投递失败应去重为 1 行: {log}");
        assert!(log.contains("mock 网络不可达"), "错误文本入日志: {log}");
    }

    /// W2-2c:FORCED_FINISH_AFTER 超时兜底分支同样处理 —— 强制 Finish
    /// 失败也降级补发纯文本 + 记 app_log。
    // HOME_ENV_LOCK 跨 await 持有是刻意的:串行化 process-global 的
    // set_var(HOME 重定向),防并行测试互踩。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(start_paused = true)]
    async fn forced_finish_failure_also_falls_back() {
        let _lock = HOME_ENV_LOCK.lock();
        let home = HomeGuard::new();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let transport = Arc::new(FailingTransport::default());
        let sink = ChannelEventSink::new(tx);
        let generation = super::super::outbound::next_generation();
        let handle = spawn_writer(
            transport.clone(),
            // 与 forced_finish_after_timeout 用不同 chat_id:强制收尾的
            // 节流键(含错误文本里的 chat_id)借此错开,两个测试在 60s
            // 窗口内互不影响。
            "chat-timeout-fail".into(),
            generation,
            rx,
            Duration::from_millis(10),
        );

        sink.emit(text_delta("c1", "半截"));
        // 不喂 ChatFinished —— 虚拟时钟跳过 10 分钟兜底接管。

        let _ = handle.await;

        let pushes = transport.pushes.lock().unwrap().clone();
        assert_eq!(pushes.len(), 1, "超时 Finish 失败也应补发: {pushes:?}");
        assert!(pushes[0].1.contains("卡片更新失败"));
        assert!(home.app_log_content().contains("outbound_delivery_failed"));
    }

    #[test]
    fn remote_grant_request_preview_scrubs_obfuscated_and_multiline_env_secrets_before_200_cap() {
        let gh_plain = "ghp_1234567890abcdef1234567890abcdef1234";
        let gh_obf = "ghp_\u{200B}1234567890abcdef1234567890abcdef1234";
        let email_obf = "alice\u{200B}@example.com";
        let env_pw = "env_secret_val_99";
        let ant_secret = "sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

        let emit_preview = |raw_preview: String| -> String {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let sink = ChannelEventSink::new(tx);
            sink.emit(LlmEvent::TuiControlGrantRequested {
                conversation_id: "conv-prev".into(),
                tab_id: "pane-r1".into(),
                agent_id: "claude-code".into(),
                pid: 0,
                ts: 123,
                grant_id: Some("grant-prev".into()),
                device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
                device_name: Some("Studio Mac".into()),
                generation: Some("gen-4".into()),
                preview: Some(raw_preview),
            });
            match rx.try_recv().unwrap().update {
                OutboundUpdate::GrantRequest { detail, .. } => detail,
                other => panic!("expect GrantRequest, got {other:?}"),
            }
        };

        // 1) 零宽混淆 + 跨行 env secret 必须全部在折行前脱敏
        let detail = emit_preview(format!("echo ok\nMY_SECRET={env_pw}\n{gh_obf} {email_obf}"));
        assert!(
            !detail.contains(gh_plain) && !detail.contains("ghp_"),
            "{detail}"
        );
        assert!(!detail.contains("alice@example.com"), "{detail}");
        assert!(!detail.contains(env_pw), "{detail}");
        assert!(detail.contains("[REDACTED:env-var-secret]"), "{detail}");
        assert!(detail.contains("[REDACTED:email]"), "{detail}");

        // 2) 超 200 字符的 preview：secret 位于第 185 字符，必须先脱敏再截断，不能被截断切碎漏出明文前缀
        let padded = format!("{} {ant_secret}", "x".repeat(185));
        let capped_detail = emit_preview(padded);
        assert!(
            !capped_detail.contains("sk-ant-api03") && !capped_detail.contains(ant_secret),
            "200 字符截断前必须先完成 secret 脱敏: {capped_detail}"
        );
        let preview_part = capped_detail.split("preview=").nth(1).unwrap();
        assert!(preview_part.chars().count() <= 200, "{preview_part}");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn writer_with_grant_hook_tracks_sending_sent_failed_and_non_receipt_transports() {
        let _lock = HOME_ENV_LOCK.lock();
        let _home = HomeGuard::new();

        #[derive(Debug, Clone, PartialEq, Eq)]
        enum Trace {
            Sending(String, RemoteGrantCardMeta),
            SendCard(String, u64),
            Sent(String, RemoteGrantCardMeta, String),
            Failed(String, RemoteGrantCardMeta),
        }

        struct TracingHook {
            events: Arc<StdMutex<Vec<Trace>>>,
        }

        impl RemoteGrantCardHook for TracingHook {
            fn on_sending(&self, chat_id: &str, meta: &RemoteGrantCardMeta) {
                self.events
                    .lock()
                    .unwrap()
                    .push(Trace::Sending(chat_id.to_owned(), meta.clone()));
            }
            fn on_sent(&self, chat_id: &str, meta: &RemoteGrantCardMeta, message_id: String) {
                self.events.lock().unwrap().push(Trace::Sent(
                    chat_id.to_owned(),
                    meta.clone(),
                    message_id,
                ));
            }
            fn on_send_failed(&self, chat_id: &str, meta: &RemoteGrantCardMeta) {
                self.events
                    .lock()
                    .unwrap()
                    .push(Trace::Failed(chat_id.to_owned(), meta.clone()));
            }
        }

        struct ScriptedGrantTransport {
            events: Arc<StdMutex<Vec<Trace>>>,
            reply: Result<Option<String>, String>,
        }

        #[async_trait]
        impl ChannelTransport for ScriptedGrantTransport {
            async fn send_update(
                &self,
                _chat_id: &str,
                _update: &TaggedUpdate,
            ) -> Result<(), String> {
                Ok(())
            }
            async fn push_text(&self, _chat_id: &str, _text: &str) -> Result<(), String> {
                Ok(())
            }
            async fn send_grant_card(
                &self,
                chat_id: &str,
                generation: u64,
                _title: &str,
                _detail: &str,
                _fingerprint: &str,
            ) -> Result<Option<String>, String> {
                self.events
                    .lock()
                    .unwrap()
                    .push(Trace::SendCard(chat_id.to_owned(), generation));
                self.reply.clone()
            }
        }

        let expected_meta = RemoteGrantCardMeta {
            grant_id: "grant-hook-1".into(),
            device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
            pane_id: "pane-r9".into(),
            agent_id: "claude-code".into(),
            generation: "gen-9".into(),
            conversation_id: Some("conv-hook-1".into()),
        };

        let emit_remote_grant = |sink: &ChannelEventSink| {
            sink.emit(LlmEvent::TuiControlGrantRequested {
                conversation_id: "conv-hook-1".into(),
                tab_id: "pane-r9".into(),
                agent_id: "claude-code".into(),
                pid: 0,
                ts: 1,
                grant_id: Some("grant-hook-1".into()),
                device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
                device_name: Some("Node B".into()),
                generation: Some("gen-9".into()),
                preview: Some("cargo test".into()),
            });
            sink.emit(chat_finished(None));
        };

        // 1) 成功回执（飞书场景）：严格按 on_sending -> send_grant_card -> on_sent(message_id)
        let trace_ok = Arc::new(StdMutex::new(Vec::new()));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = ChannelEventSink::new(tx);
        let gen_ok = super::super::outbound::next_generation();
        let handle = spawn_writer_with_grant_hook(
            Arc::new(ScriptedGrantTransport {
                events: trace_ok.clone(),
                reply: Ok(Some("om_msg_99".into())),
            }),
            "oc_feishu_1".into(),
            gen_ok,
            rx,
            Duration::from_millis(10),
            Some(Arc::new(TracingHook {
                events: trace_ok.clone(),
            })),
        );
        emit_remote_grant(&sink);
        handle.await.unwrap();
        assert_eq!(
            *trace_ok.lock().unwrap(),
            vec![
                Trace::Sending("oc_feishu_1".into(), expected_meta.clone()),
                Trace::SendCard("oc_feishu_1".into(), gen_ok),
                Trace::Sent(
                    "oc_feishu_1".into(),
                    expected_meta.clone(),
                    "om_msg_99".into()
                ),
            ]
        );

        // 2) 发送失败：严格按 on_sending -> send_grant_card -> on_send_failed
        let trace_err = Arc::new(StdMutex::new(Vec::new()));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = ChannelEventSink::new(tx);
        let gen_err = super::super::outbound::next_generation();
        let handle = spawn_writer_with_grant_hook(
            Arc::new(ScriptedGrantTransport {
                events: trace_err.clone(),
                reply: Err("feishu network down".into()),
            }),
            "oc_feishu_2".into(),
            gen_err,
            rx,
            Duration::from_millis(10),
            Some(Arc::new(TracingHook {
                events: trace_err.clone(),
            })),
        );
        emit_remote_grant(&sink);
        handle.await.unwrap();
        assert_eq!(
            *trace_err.lock().unwrap(),
            vec![
                Trace::Sending("oc_feishu_2".into(), expected_meta.clone()),
                Trace::SendCard("oc_feishu_2".into(), gen_err),
                Trace::Failed("oc_feishu_2".into(), expected_meta.clone()),
            ]
        );

        // 3) 非飞书无 message_id 回执（Ok(None)）：不得误标失败，也不调用 on_sent
        let trace_none = Arc::new(StdMutex::new(Vec::new()));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = ChannelEventSink::new(tx);
        let gen_none = super::super::outbound::next_generation();
        let handle = spawn_writer_with_grant_hook(
            Arc::new(ScriptedGrantTransport {
                events: trace_none.clone(),
                reply: Ok(None),
            }),
            "chat_none".into(),
            gen_none,
            rx,
            Duration::from_millis(10),
            Some(Arc::new(TracingHook {
                events: trace_none.clone(),
            })),
        );
        emit_remote_grant(&sink);
        handle.await.unwrap();
        assert_eq!(
            *trace_none.lock().unwrap(),
            vec![
                Trace::Sending("chat_none".into(), expected_meta),
                Trace::SendCard("chat_none".into(), gen_none),
            ]
        );
    }
}
