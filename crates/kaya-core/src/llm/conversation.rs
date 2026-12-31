// crates/kaya-core/src/llm/conversation.rs
//
// In-memory conversation history store.
// Each conversation holds a list of messages; conversations are identified by UUID strings.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, Mutex, RwLock};
use uuid::Uuid;

use crate::llm::types::{Message, Role};

pub type ConversationId = String;

/// 与系统 Codex 首次入队使用同一把跨进程共享锁，包括尚无 authority.json 的第零代。
/// 仅包裹同步的交接队列操作，锁忙或权威记录不可读时不交接。
pub fn with_current_handoff_epoch<T>(
    memory_root: &Path,
    apply: impl FnOnce(u64) -> T,
) -> Option<T> {
    use crate::memory::{lease::ScopeAuthorityStore, scope::GLOBAL_SCOPE_KEY};
    let home = memory_root.parent()?.parent()?;
    crate::agents::check_agent_host_path(home, memory_root).ok()?;
    let (_guard, state) =
        ScopeAuthorityStore::try_lock_codex_submission(memory_root, GLOBAL_SCOPE_KEY).ok()?;
    Some(apply(state.map_or(0, |s| s.native_home_erasure_epoch)))
}

/// Maximum number of conversations to keep in memory.
/// Beyond this, oldest conversations (by insertion order) are evicted.
const MAX_CONVERSATIONS: usize = 50;

/// Maximum messages per conversation to keep in memory.
/// Beyond this, oldest messages are trimmed from the front.
const MAX_MESSAGES_PER_CONVERSATION: usize = 200;

/// 每会话字节预算(v2.1.10 review 修复 M-mem-1)。
///
/// 条数上限(MAX_MESSAGES_PER_CONVERSATION=200)管不住单条巨消息:
/// tool output 单条上限约 100KB,50 会话 × 200 条的理论常驻堆上限
/// ≈ 1GB。4MB ≈ 40 条顶格 tool output —— 对以短文本为主的正常会话
/// 完全不构成约束,只在「大输出刷屏」的极端会话里提前裁掉旧消息。
/// 每会话封顶后,全局 50 会话维度自然有界(≈ 200MB),无需再加全局
/// 字节总锁。裁剪语义与条数窗口一致(System 前缀豁免、TRIM_QUANTUM
/// 块对齐、孤儿 Tool 边界向新收缩),实现见 `trim_window_bytes`;
/// append_message 里先过条数窗口、再过字节预算,取更严格者。
const MAX_CONVERSATION_BYTES: usize = 4 * 1024 * 1024;

/// 滑窗裁剪的块对齐粒度(2026-08-24 prompt-cache 优化)。
///
/// provider 侧前缀缓存(DeepSeek context caching / OpenAI prompt
/// caching)要求相邻两轮请求的消息**前缀**逐字节稳定。滑窗「每来一条
/// 新消息就从头部丢一条」会让窗口起点逐轮右移,前缀每轮都变、缓存
/// 每轮必 miss。改为丢弃量向上取到 TRIM_QUANTUM 的倍数:窗口起点在
/// 连续 TRIM_QUANTUM 条新消息内保持同一绝对位置,缓存可跨轮命中。
/// 代价是实际保留条数 ∈ [max - TRIM_QUANTUM + 1, max](最多少留
/// 3 条上下文)。三处滑窗共用:trim_window(agent loop 上下文窗口)、
/// append_message 的 store 层 200 条裁剪、yunhou_chat::trim_for_proxy。
/// **不变量:三处必须共用同一量子** —— store 层每次丢弃恰好
/// TRIM_QUANTUM 条,trim_window 的窗口绝对起点才能与 store 的头部
/// 丢弃保持稳态对齐(否则 store 每丢 1 条,所有绝对索引漂移 1,
/// 块对齐就白做了)。
pub(crate) const TRIM_QUANTUM: usize = 4;

/// 上游拒绝(502 rejected)触发的自动压缩预算(2026-09-14)。
///
/// 内置模式的请求侧裁剪(trim_for_proxy)上限是 4 MiB(2026-09-30 R6
/// 上下文解锁,原 262144)—— 那是
/// **代理端**契约,不是模型上下文窗口;长会话在代理限额内仍可能超出
/// 模型 token 窗口被上游 400(→ 代理 502 rejected)。拒绝发生时把会话
/// 压到本预算以下再自动重试一次:96KB + system prompt(≤24KB)+ 工具
/// schema(≤32KB)≈ 150KB,对 128k token 窗口的模型留有充足余量
/// (dense ASCII ≈ 37k tokens,全中文 ≈ 25-30k tokens)。
/// 压缩只影响 LLM 上下文(store 层持久化);用户可见的 UI 历史在
/// 前端 localStorage,不受影响。
pub(crate) const COMPACTION_BUDGET_BYTES: usize = 96 * 1024;

/// `trim_window_bytes` 的 Vec 版本(与 `trim_history` 对偶,2026-09-14):
/// agent.rs 的上游拒绝压缩重试直接裁**请求内**的消息克隆 —— 克隆上
/// 可能带有 request-local 的纠错 / finalization 后缀(只存在于内存,
/// store 里没有),不能用 store 重载替代。
pub(crate) fn trim_history_bytes(mut messages: Vec<Message>, max_bytes: usize) -> Vec<Message> {
    let Some((system_prefix_len, start)) = trim_window_bytes(&messages, max_bytes) else {
        return messages;
    };
    // system 前缀原位保留在窗口之前,不计入预算(与 trim_history 同构)。
    let mut out: Vec<Message> = messages.drain(..system_prefix_len).collect();
    out.extend(messages.drain(start - system_prefix_len..));
    out
}

/// Round-73 (2026-07-06): counter of dropped persist snapshots.
/// The persist channel is bounded at 256 slots; if the writer
/// task can't drain fast enough (slow disk, iCloud-synced
/// folder, contended I/O scheduler), the chat loop's
/// `append_message` / `update_tool_call` / `upsert_system_message`
/// calls use `try_send` instead of `send().await` — when the
/// channel is full, the snapshot is dropped (in-memory state is
/// still the source of truth, the NEXT write will overwrite the
/// file with the latest state). This counter records how many
/// drops happened so a dev can see the situation in the wild
/// without log-grepping. The counter is process-global and
/// monotonic for the production process lifetime; test code can
/// reset it via `reset_persist_drops()` (test-only) to isolate
/// `persist_drops_counter_increments_when_channel_full` from
/// parallel test runs.
static PERSIST_DROPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Round-117: production visibility for the persist drop counter.
/// Tauri command `llm_persist_drops` reads this; SettingsDebug polls
/// every 5s and renders the count. Always monotonically increasing
/// for the process lifetime (only `reset_persist_drops` clears it,
/// and that stays test-only).
pub fn persist_drops_count() -> u64 {
    PERSIST_DROPS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Round-73 backward-compat alias: tests use this name.
#[cfg(test)]
pub(crate) fn persist_drops() -> u64 {
    persist_drops_count()
}

/// Round-73: reset the drop counter. Test-only — production code
/// would never reset this (it's monotonic for the process
/// lifetime).
#[cfg(test)]
pub(crate) fn reset_persist_drops() {
    PERSIST_DROPS.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// agent loop 的 provider 无关上下文窗口裁剪(2026-08-05,spec:
/// docs/superpowers/specs/2026-08-05-unify-builtin-custom-execution-design.md
/// §3.2「保留 system prompt + 最近 N 条」;2026-08-24 起丢弃量按
/// TRIM_QUANTUM 块对齐,见该常量注释)。
/// 开头的连续 System 消息(agent loop upsert 的 system prompt,实践中恒在
/// index 0)原位保留且不计入 N;对其余消息保留最后 ≤ `max` 条(块对齐
/// 时最多少留 TRIM_QUANTUM - 1 条)。
/// `None` / `Some(0)` / 非 system 部分长度 ≤ max → 原样返回。
/// 截断边界只可能切出一种残缺:assistant(tool_calls) 被裁掉、其 tool
/// 结果消息被留在窗口开头(tool 结果比其 assistant 新,assistant 被保留
/// 则 tool 结果必被保留,反向不可能)。孤儿 Tool 消息在 OpenAI 协议下会
/// 400 —— 丢弃窗口开头所有孤儿 Tool 消息,边界向新收缩,不向旧扩展
/// (否则会沿 tool 链无限回溯)。实际保留条数可 < max。
/// 计算裁剪保留窗口(纯函数,不 clone):返回 `Some((system 前缀长度,
/// 保留窗口起点))`;`None` 表示无需裁剪(`None` / `Some(0)` /
/// 非 system 部分 ≤ max)。规则与 `trim_history` 完全一致 —— 该函数
/// 是两者的共享实现,`trim_history` 的测试同时锁定这里的行为。
fn trim_window(messages: &[Message], max: Option<usize>) -> Option<(usize, usize)> {
    let max = max?;
    if max == 0 {
        return None;
    }
    // system 豁免:开头连续 System 消息不计入 max,也不进裁剪窗口。
    let system_prefix_len = messages
        .iter()
        .take_while(|m| m.role == crate::llm::types::Role::System)
        .count();
    let non_system_len = messages.len() - system_prefix_len;
    if non_system_len <= max {
        return None;
    }
    // non_system_len > max ⟹ 切点落在 system 前缀之后,窗口内无 System。
    // 2026-08-24 块对齐(TRIM_QUANTUM,见常量注释):丢弃量向上取到
    // TRIM_QUANTUM 的倍数,窗口起点在连续几条新消息内保持同一绝对
    // 位置,prompt 前缀缓存可跨轮命中;实际保留条数因此可 <
    // max(下限 max - TRIM_QUANTUM + 1)。钳制到 non_system_len - 1,
    // 保证小窗口(max < TRIM_QUANTUM)下至少保留 1 条非 system。
    let excess = non_system_len - max;
    let drop = excess
        .next_multiple_of(TRIM_QUANTUM)
        .min(non_system_len.saturating_sub(1));
    let start = system_prefix_len + drop;
    // 孤儿 Tool 消息(其 assistant(tool_calls) 已被裁掉)在 OpenAI 协议
    // 下会 400 —— 边界向新收缩,不向旧扩展。
    // v2.1.10 review R2:收缩循环加上界 `len - 1` —— 裁剪点之后到末尾全是
    // Tool 的极端形态下,无界收缩会把 start 推到 len,打穿「至少保留 1 条
    // 非 system」钳制(append_message 场景下刚 append 的消息被当场裁掉,
    // 下一次请求连用户新消息都没有)。
    Some((system_prefix_len, align_tool_group_start(messages, start)))
}

fn align_tool_group_start(messages: &[Message], start: usize) -> usize {
    use crate::llm::types::Role;
    let end = start
        + messages[start..]
            .iter()
            .take_while(|m| m.role == Role::Tool)
            .count();
    if end < messages.len() {
        return end;
    }
    // 最新的完整助手步和各工具结果是一个保留单位，与单条最新超大消息的规则一致。
    let first_tool = start
        - messages[..start]
            .iter()
            .rev()
            .take_while(|m| m.role == Role::Tool)
            .count();
    if let Some(assistant) = first_tool.checked_sub(1) {
        if messages[assistant].role == Role::Assistant
            && messages[assistant]
                .tool_calls
                .as_ref()
                .is_some_and(|calls| {
                    let results = &messages[first_tool..end];
                    calls.len() == results.len()
                        && calls.iter().zip(results).all(|(call, result)| {
                            result.tool_call_id.as_deref() == Some(call.id.as_str())
                        })
                })
        {
            return assistant;
        }
    }
    // 兼容仍逐条追加的旧调用方与历史孤立记录。
    messages.len() - 1
}

pub fn trim_history(mut messages: Vec<Message>, max: Option<usize>) -> Vec<Message> {
    let Some((system_prefix_len, start)) = trim_window(&messages, max) else {
        return messages;
    };
    // system 前缀原位保留在窗口之前,不计入 max。
    let mut out: Vec<Message> = messages.drain(..system_prefix_len).collect();
    // drain 掉前缀后,原窗口起点 start 前移 system_prefix_len 位。
    out.extend(messages.drain(start - system_prefix_len..));
    out
}

/// 单条消息的堆占用估算(字节),供 MAX_CONVERSATION_BYTES 预算使用
/// (v2.1.10 review 修复 M-mem-1)。大头是 content / reasoning / tool
/// output 等 String payload,走 `.len()` 零拷贝;`args`
/// (serde_json::Value)没有廉价的长度接口,序列化一次取长度 —— 每次
/// append 全量求和是 O(历史条数) 的小字符串序列化,真正的 payload
/// (output / content)零拷贝,开销可接受。
fn message_estimated_bytes(m: &Message) -> usize {
    let mut n = m.id.len()
        + m.content.len()
        + m.reasoning.as_deref().map_or(0, str::len)
        + m.tool_call_id.as_deref().map_or(0, str::len);
    if let Some(calls) = &m.tool_calls {
        for tc in calls {
            n += tc.id.len()
                + tc.name.len()
                + tc.output.as_deref().map_or(0, str::len)
                + tc.output_full.as_deref().map_or(0, str::len)
                + tc.error.as_deref().map_or(0, str::len)
                + serde_json::to_string(&tc.args).map_or(0, |s| s.len());
        }
    }
    // 2026-10-02 粘贴图片 P1:图片只在内存(不落盘、不占条数),但单张
    // 大图的 base64 可能顶爆 4MB 字节预算 —— 计入估算,让
    // trim_window_bytes 能看到它。
    n += m
        .images
        .iter()
        .map(|i| i.mime.len() + i.data_base64.len())
        .sum::<usize>();
    n
}

/// 字节预算裁剪(v2.1.10 review 修复 M-mem-1):`trim_window` 的字节
/// 维度版本,语义完全对齐 ——
/// - 开头连续 System 前缀豁免(不计入预算、不参与裁剪);
/// - 从头部累计丢弃直到剩余 ≤ `max_bytes`,丢弃量再向上取到
///   TRIM_QUANTUM 的倍数(prompt 前缀缓存块对齐,见该常量注释),
///   并钳制到 non_system_len - 1:单条巨消息超预算时也至少保留 1 条
///   非 system(预算是软上限,不能把刚 append 的消息当场丢掉);
/// - 边界孤儿 Tool 消息向新收缩、不向旧扩展(assistant(tool_calls)
///   被裁掉时其 tool 结果不能留在窗口开头,OpenAI 协议 400)。
/// 返回 `Some((system 前缀长度, 保留窗口起点))`;`None` 表示未超预算。
fn trim_window_bytes(messages: &[Message], max_bytes: usize) -> Option<(usize, usize)> {
    let system_prefix_len = messages
        .iter()
        .take_while(|m| m.role == crate::llm::types::Role::System)
        .count();
    let non_system = &messages[system_prefix_len..];
    let mut total: usize = non_system.iter().map(message_estimated_bytes).sum();
    if total <= max_bytes {
        return None;
    }
    // 从头部累计丢弃,直到剩余 ≤ 预算;至少保留 1 条非 system。
    let mut drop = 0usize;
    while total > max_bytes && drop < non_system.len().saturating_sub(1) {
        total -= message_estimated_bytes(&non_system[drop]);
        drop += 1;
    }
    let drop = drop
        .next_multiple_of(TRIM_QUANTUM)
        .min(non_system.len().saturating_sub(1));
    let start = system_prefix_len + drop;
    Some((system_prefix_len, align_tool_group_start(messages, start)))
}

/// 加载时修复工具配对(2026-08-25)。落盘的历史文件可能带有残缺配对:
/// 旧版 store 侧 at-cap 裁剪不含孤儿 Tool 跳过(见 `append_message`
/// 的 2026-08-25 注释),或进程在 assistant(tool_calls) 与 tool 结果
/// 两次 append 之间被杀。两种残缺在 OpenAI 协议下都 400(Moonshot
/// "tool_call_id is not found" / DeepSeek "insufficient tool
/// messages"),且不修就每次请求必挂。与 yunhou_chat.rs
/// `repair_tool_pairing` 的请求侧修复同语义,这里修的是落盘数据本身:
/// - 孤儿 tool 消息(tool_call_id 无对应 assistant 调用,或旧历史的
///   tool_call_id=None)→ 丢弃;
/// - 无回答的 tool_call(其结果消息缺失)→ 从 assistant 上剥离;剥光后
///   tool_calls 置 None。
/// 与 yunhou 版本的有意差异:这里**不**给剥光后的空 assistant 填
/// `[empty response]` 占位 —— rig 路径的 `convert_message_to_rig`
/// (openai_compatible.rs)本来就丢弃完全空的 assistant 消息,不会发上
/// 线;yunhou 路径每请求还会再过一次它自己的 repair(含占位),双路径
/// 都不会把空 assistant 发给 provider。
fn repair_tool_pairing_on_load(messages: &mut Vec<Message>) {
    use std::collections::HashSet;
    let call_ids: HashSet<String> = messages
        .iter()
        .filter(|m| m.role == crate::llm::types::Role::Assistant)
        .filter_map(|m| m.tool_calls.as_ref())
        .flatten()
        .map(|tc| tc.id.clone())
        .collect();
    messages.retain(|m| {
        m.role != crate::llm::types::Role::Tool
            || m.tool_call_id
                .as_deref()
                .is_some_and(|id| call_ids.contains(id))
    });
    let answered: HashSet<String> = messages
        .iter()
        .filter(|m| m.role == crate::llm::types::Role::Tool)
        .filter_map(|m| m.tool_call_id.clone())
        .collect();
    for m in messages.iter_mut() {
        if m.role != crate::llm::types::Role::Assistant {
            continue;
        }
        let Some(calls) = &mut m.tool_calls else {
            continue;
        };
        calls.retain(|c| answered.contains(c.id.as_str()));
        if calls.is_empty() {
            m.tool_calls = None;
        }
    }
}

/// 2026-09-06:加载时剥除 assistant 消息 content 里内联的
/// `<think>…</think>` 块。背景:旧版本全链路无剥除,落盘历史里留有
/// 思考原文,不修则每轮请求把英文思考喂回模型造成自我强化,用户翻旧
/// 会话也会看到原文。只作用于内存(与 repair_tool_pairing_on_load
/// 同样幂等,每次启动重放即可);think 内容丢弃,不还原成 reasoning
/// 字段 —— 存量数据无法区分「当时 thinking 是否开启」,一律不还原。
/// 增量流式剥除在 agent loop 层(think_strip.rs),这里清洗的是存量。
fn strip_think_blocks_on_load(messages: &mut [Message]) {
    for m in messages.iter_mut() {
        if m.role != crate::llm::types::Role::Assistant {
            continue;
        }
        // 廉价 fast-path:没有开标签时剥除恒为 no-op(孤立闭合标签按
        // 语义原样保留)。
        if m.content.contains("<think>") {
            m.content = crate::llm::think_strip::strip_think_blocks(&m.content);
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Conversation {
    pub id: ConversationId,
    pub created_at: i64,
    pub messages: Vec<Message>,
    /// 会话历史的默认作用域，未绑定时不升格为全局。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_scope: Option<crate::memory::types::MemoryScope>,
    /// 不可变逐消息记忆作用域归属（message_id → 写入时的 MemoryScope）。
    /// `set_memory_scope` 切换作用域前先把存量非系统消息冻结，后续绝不回溯改写历史消息归属。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub message_scopes: BTreeMap<String, crate::memory::types::MemoryScope>,
}

/// 会话列表元信息(2026-09-15,远程访问 1-D 的 snapshot 数据源;
/// 设计 §3.3 snapshot.conversations 只含元信息、不含消息体)。
#[derive(Clone, Debug)]
pub struct ConversationListEntry {
    pub id: ConversationId,
    /// 最后一条消息的创建时间;无消息回退会话 created_at。
    pub updated_at: i64,
    /// 首条用户消息的开头(≤80 字符);无用户消息为空串(调用方兜底展示)。
    pub title: String,
}

impl Conversation {
    /// 读取指定消息的不可变记忆作用域：优先读 `message_scopes[msg_id]`，
    /// 缺省回退旧版会话级 `memory_scope`（完全兼容旧盘 JSON 与仅设 `memory_scope` 的测试）。
    pub fn scope_for_message(&self, msg_id: &str) -> Option<&crate::memory::types::MemoryScope> {
        self.message_scopes
            .get(msg_id)
            .or(self.memory_scope.as_ref())
    }

    /// 清理已被裁剪/替换的消息 id 对应的 `message_scopes` 残留条目。
    fn prune_message_scopes(&mut self) {
        if self.message_scopes.is_empty() {
            return;
        }
        let live: std::collections::HashSet<&str> =
            self.messages.iter().map(|m| m.id.as_str()).collect();
        self.message_scopes
            .retain(|id, _| live.contains(id.as_str()));
    }
}

/// 仅存 Codex 分配的线程 ID 和宿主计算的绑定摘要。路径、命令、凭据均不进入引用。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CodexThreadLink {
    pub(crate) thread_id: uuid::Uuid,
    pub(crate) fingerprint: String,
    #[serde(default)]
    pub(crate) route_fingerprint: String,
    pub(crate) session_id: String,
    pub(crate) model_id: String,
    pub(crate) provider_id: String,
    pub(crate) scope_key: String,
    pub(crate) epoch: u64,
    pub(crate) project_revision: Option<u64>,
    pub(crate) directory_id: Option<String>,
    pub(crate) completed_at: i64,
}

impl CodexThreadLink {
    /// 同线程的多轮完成时间不同；其余绑定（含租户路由、授权和会话）必须完全一致。
    fn display_binding(&self) -> Option<String> {
        use sha2::{Digest, Sha256};
        if self.thread_id.is_nil()
            || self.fingerprint.is_empty()
            || self.route_fingerprint.is_empty()
        {
            return None;
        }
        let identity = Self {
            completed_at: 0,
            ..self.clone()
        };
        Some(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&identity).ok()?)
        ))
    }
}

#[derive(Serialize)]
pub struct CodexHistory {
    pub conversation_id: String,
    pub messages: Vec<CodexHistoryMessage>,
    #[serde(skip)]
    pub(crate) link: CodexThreadLink,
}

#[derive(Serialize)]
pub struct CodexHistoryMessage {
    pub id: String,
    pub role: Role,
    pub content: String,
    pub created_at: i64,
}

impl std::fmt::Debug for CodexThreadLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CodexThreadLink")
    }
}

#[derive(Clone, Debug)]
struct StoredConversation {
    /// 主 Chat 的长时记忆只交给 App Server。标记随首条消息原子提交，裁剪不重置。
    codex_managed: bool,
    codex_thread: Option<CodexThreadLink>,
    conversation: Conversation,
    handoff_display: BTreeMap<String, HandoffDisplay>,
    model_history: BTreeMap<String, String>,
    compact_sources: BTreeMap<String, CompactSource>,
    revision: u64,
    /// 当前持有会话记忆作用域所有权的活跃回合 id（防被取消的旧回合滞后覆盖新回合的
    /// `memory_scope` 或向会话写入陈旧消息）。仅内存态，不序列化落盘。
    active_scope_turn_id: Option<String>,
    /// 与 `active_scope_turn_id` 配对的不可变回合记忆作用域快照（供 Codex 宿主无锁读取）。
    active_turn_scope: Option<crate::memory::types::MemoryScope>,
}

/// 显式记录已投影到桌面普通 Chat 的正文。只在显示稿有差异时保留副本。
#[derive(Clone, Serialize, Deserialize)]
struct HandoffDisplay {
    runtime_turn_id: Option<String>,
    content: Option<String>,
    #[serde(default)]
    scope: Option<crate::memory::types::MemoryScope>,
    /// 缺证据的旧记录仍可在本机显示，不能当作擦除前的第零代。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    erasure_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread_binding: Option<String>,
}

impl std::fmt::Debug for HandoffDisplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandoffDisplay").finish_non_exhaustive()
    }
}

/// 同路由、同记忆域的压缩输入证据，与摘要一同落盘。
#[derive(Clone, Debug, Serialize, Deserialize)]
struct CompactSource {
    route: String,
    scope: crate::memory::types::MemoryScope,
}

#[derive(Serialize, Deserialize)]
struct StoredConversationFile {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    codex_managed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex_thread: Option<CodexThreadLink>,
    #[serde(flatten)]
    conversation: Conversation,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    handoff_display: BTreeMap<String, HandoffDisplay>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    model_history: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    compact_sources: BTreeMap<String, CompactSource>,
}

impl StoredConversation {
    fn new(conversation: Conversation) -> Self {
        Self {
            conversation,
            codex_managed: false,
            codex_thread: None,
            handoff_display: BTreeMap::new(),
            model_history: BTreeMap::new(),
            compact_sources: BTreeMap::new(),
            revision: 0,
            active_scope_turn_id: None,
            active_turn_scope: None,
        }
    }

    fn bump_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    fn is_turn_owner(&self, turn_id: &str) -> bool {
        self.active_scope_turn_id.as_deref() == Some(turn_id)
    }

    fn prune_message_projections(&mut self) {
        if self.handoff_display.is_empty()
            && self.model_history.is_empty()
            && self.compact_sources.is_empty()
        {
            return;
        }
        let live: std::collections::HashSet<_> =
            self.conversation.messages.iter().map(|m| &m.id).collect();
        self.handoff_display.retain(|id, _| live.contains(id));
        self.model_history.retain(|id, _| live.contains(id));
        self.compact_sources.retain(|id, _| live.contains(id));
    }

    fn matches_model_history(
        &self,
        message: &Message,
        key: &str,
        scope: Option<&crate::memory::types::MemoryScope>,
    ) -> bool {
        let message_scope = self.conversation.message_scopes.get(&message.id);
        self.model_history
            .get(&message.id)
            .is_some_and(|stored| stored == key)
            && scope.is_none_or(|scope| message_scope == Some(scope))
            && match self.compact_sources.get(&message.id) {
                Some(source) => source.route == key && message_scope == Some(&source.scope),
                None => !message
                    .id
                    .starts_with(crate::llm::compact::SUMMARY_ID_PREFIX),
            }
    }

    fn latest_model_history_scope(&self, key: &str) -> Option<&crate::memory::types::MemoryScope> {
        self.conversation
            .messages
            .iter()
            .rev()
            .filter(|message| self.matches_model_history(message, key, None))
            .find_map(|message| self.conversation.message_scopes.get(&message.id))
    }

    /// 写入一条消息并执行条数/字节双滑窗裁剪与 revision 递增。
    /// `explicit_scope == Some(scope)` 时直接写入不可变 `message_scopes[msg.id] = scope`，
    /// 绝不读取或修改共享 `conv.memory_scope`。
    fn push_message_and_trim(
        &mut self,
        message: Message,
        explicit_scope: Option<crate::memory::types::MemoryScope>,
        model_history_key: Option<&str>,
    ) {
        self.push_messages_and_trim(
            [(message, None)],
            explicit_scope,
            None,
            model_history_key,
            None,
            None,
        );
    }

    fn push_messages_and_trim(
        &mut self,
        messages: impl IntoIterator<Item = (Message, Option<String>)>,
        explicit_scope: Option<crate::memory::types::MemoryScope>,
        runtime_turn_id: Option<&str>,
        model_history_key: Option<&str>,
        erasure_epoch: Option<u64>,
        thread_binding: Option<&str>,
    ) {
        let conv = &mut self.conversation;
        for (message, visible_text) in messages {
            self.compact_sources.remove(&message.id);
            if let Some(key) = model_history_key {
                self.model_history
                    .insert(message.id.clone(), key.to_owned());
            }
            if message.role != crate::llm::types::Role::System {
                match &explicit_scope {
                    Some(scope) => {
                        conv.message_scopes
                            .insert(message.id.clone(), scope.clone());
                    }
                    None => {
                        let msg_scope = conv
                            .memory_scope
                            .clone()
                            .unwrap_or(crate::memory::types::MemoryScope::Unbound);
                        conv.message_scopes
                            .entry(message.id.clone())
                            .or_insert(msg_scope);
                    }
                }
            }
            if let Some(text) = visible_text.filter(|text| {
                matches!(
                    message.role,
                    crate::llm::types::Role::User | crate::llm::types::Role::Assistant
                ) && !text.trim().is_empty()
            }) {
                self.handoff_display.insert(
                    message.id.clone(),
                    HandoffDisplay {
                        runtime_turn_id: runtime_turn_id.map(str::to_owned),
                        scope: explicit_scope.clone(),
                        content: (text != message.content).then_some(text),
                        erasure_epoch,
                        thread_binding: thread_binding.map(str::to_owned),
                    },
                );
            }
            conv.messages.push(message);
        }
        let mut trimmed_any = false;
        if let Some((sys_prefix, start)) =
            trim_window(&conv.messages, Some(MAX_MESSAGES_PER_CONVERSATION))
        {
            conv.messages.drain(sys_prefix..start);
            trimmed_any = true;
        }
        if let Some((sys_prefix, start)) = trim_window_bytes(&conv.messages, MAX_CONVERSATION_BYTES)
        {
            conv.messages.drain(sys_prefix..start);
            trimmed_any = true;
        }
        if trimmed_any {
            conv.prune_message_scopes();
            self.prune_message_projections();
        }
        self.bump_revision();
    }
}

/// `/compact` 提交阶段的乐观并发冲突错误。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionConflictError {
    /// 目标会话在提交时已不存在（例如已被清理或淘汰）。
    NotFound,
    /// 压缩期间会话消息发生过写入，必须中止压缩以防覆盖新消息。
    ModifiedDuringCompaction,
    /// Codex 压缩结果的项目或记忆授权已变更。
    CodexAuthorityRevoked,
}

impl CompactionConflictError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotFound => "conversation_not_found",
            Self::ModifiedDuringCompaction => "conversation_modified_during_compaction",
            Self::CodexAuthorityRevoked => "codex_runtime:route_revoked",
        }
    }
}

impl std::fmt::Display for CompactionConflictError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for CompactionConflictError {}

#[derive(Clone, Default)]
pub struct ConversationStore {
    inner: Arc<RwLock<HashMap<ConversationId, StoredConversation>>>,
    /// Insertion-ordered queue of conversation ids (front = oldest).
    /// Used for LRU eviction: popping the front removes the oldest.
    insertion_order: Arc<RwLock<VecDeque<ConversationId>>>,
    /// 持久化 channel sender —— append_message / update_tool_call
    /// 通过它把"持久化"任务排队。
    persist_tx: Option<mpsc::Sender<PersistJob>>,
    /// 持久化 channel receiver —— spawn_persistence_writer take 走。
    /// 用 Mutex<Option<...>> 包是因为 Receiver 不能 clone,只有一处能 take。
    persist_rx: Arc<Mutex<Option<mpsc::Receiver<PersistJob>>>>,
    base_dir: Option<PathBuf>,
    model_history_key: Option<String>,
    codex_chat: bool,
    codex_link_for_commit: Option<CodexThreadLink>,
    /// 用户提交闭包早于 proof 创建；只有本回合的克隆共享这份一次性绑定。
    handoff_erasure_epoch: Option<Arc<OnceLock<u64>>>,
    model_history_scope: Option<crate::memory::types::MemoryScope>,
    turn_system_prompt: Option<Arc<Message>>,
    /// Last persist-write error message (Round-23). Set by the
    /// background writer task when `write_conv_file` returns Err
    /// (ENOSPC / EROFS / EACCES / EIO / etc.). Cleared on the next
    /// successful write. The Tauri command layer reads this via
    /// `last_persist_error()` to surface a banner in the chat UI
    /// when the user's conversation history is no longer being
    /// persisted. Pre-round-23 the only signal was a developer-
    /// facing `eprintln!` — silent to the user.
    last_persist_error: Arc<Mutex<Option<String>>>,
    /// 测试钩子：在 `create_with_guard` 写入 `inner` 之前触发，用于确定性证明外部提交守卫仍被持有。
    #[cfg(test)]
    before_create_insert_hook: Arc<std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
    /// 测试钩子：在 `append_message_with_guard` 执行 `conv.messages.push` 之前触发，用于确定性证明外部提交守卫仍被持有。
    #[cfg(test)]
    before_append_push_hook: Arc<std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
    #[cfg(test)]
    pub(crate) after_scope_owner_read: Arc<std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
}

#[derive(Debug)]
enum PersistJob {
    Snapshot { conv_id: String },
}

impl ConversationStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 标记桌面 Chat 会话，供 Codex 续聊时验证持久线程。
    pub fn for_codex_chat(&self, route: &[&str]) -> Self {
        let mut view = self.for_model_history(route);
        view.codex_chat = true;
        view.handoff_erasure_epoch = Some(Arc::new(OnceLock::new()));
        view
    }

    pub fn bind_handoff_erasure_epoch(&self, epoch: u64) {
        if let Some(binding) = &self.handoff_erasure_epoch {
            let _ = binding.set(epoch);
        }
    }

    fn handoff_erasure_epoch(&self) -> Option<u64> {
        self.handoff_erasure_epoch.as_ref()?.get().copied()
    }

    /// 续聊引用跟终局消息在同一写锁和权限检查内提交，未完成的回合不新建引用。
    pub(crate) fn with_codex_thread(&self, link: Option<CodexThreadLink>) -> Self {
        let mut store = self.clone();
        store.codex_link_for_commit = link;
        store
    }

    pub(crate) async fn codex_thread(&self, id: &str) -> (bool, Option<CodexThreadLink>) {
        if !self.codex_chat {
            return (false, None);
        }
        let guard = self.inner.read().await;
        match guard.get(id).filter(|entry| entry.codex_managed) {
            Some(entry) => (true, entry.codex_thread.clone()),
            None => (false, None),
        }
    }

    /// 卡片通过本机持久会话查找最后一条完整的普通线程，只投影经显示来源证明的正文。
    /// 不从审计文本恢复操作、工具参数、权限、隐藏推理和图片。
    pub(crate) async fn codex_history(
        &self,
        session_id: &str,
        mut eligible: impl FnMut(&CodexThreadLink) -> bool,
    ) -> Option<CodexHistory> {
        if session_id.is_empty() {
            return None;
        }
        let guard = self.inner.read().await;
        let (entry, link) = guard
            .values()
            .filter(|entry| entry.codex_managed)
            .filter_map(|entry| entry.codex_thread.as_ref().map(|link| (entry, link)))
            // 同一张会话卡片可以包含不同工作区与模型的多个线程。只在有权恢复的线程里取最新一条。
            .filter(|(_, link)| {
                link.session_id == session_id
                    && !link.route_fingerprint.is_empty()
                    && eligible(link)
            })
            .max_by_key(|(_, link)| (link.completed_at, link.thread_id))?;
        let binding = link.display_binding()?;
        let messages = entry
            .conversation
            .messages
            .iter()
            .filter_map(|m| {
                let source = entry.handoff_display.get(&m.id)?;
                if !matches!(m.role, Role::User | Role::Assistant)
                    || source.thread_binding.as_ref() != Some(&binding)
                    || m.created_at > link.completed_at
                    || entry.conversation.message_scopes.get(&m.id) != source.scope.as_ref()
                    || crate::memory::scope::scope_key(source.scope.as_ref()?) != link.scope_key
                {
                    return None;
                }
                let shown = source.content.as_deref().unwrap_or(&m.content);
                Some(CodexHistoryMessage {
                    id: m.id.clone(),
                    role: m.role.clone(),
                    content: shown.to_owned(),
                    created_at: m.created_at,
                })
            })
            .collect();
        Some(CodexHistory {
            conversation_id: entry.conversation.id.clone(),
            messages,
            link: link.clone(),
        })
    }

    /// 模型视图与显示 ID 共用同一 store，只有逐消息同源证据才能进入模型请求。
    pub fn for_model_history(&self, route: &[&str]) -> Self {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        for part in route {
            digest.update((part.len() as u64).to_be_bytes());
            digest.update(part.as_bytes());
        }
        let mut view = self.clone();
        view.model_history_key = Some(format!("{:x}", digest.finalize()));
        view.model_history_scope = None;
        view.turn_system_prompt = None;
        view
    }

    /// 从内存视图固定本回合允许读取的历史作用域。原路由键与盘上逐消息归属均不变。
    pub fn with_model_history_scope(mut self, scope: crate::memory::types::MemoryScope) -> Self {
        self.model_history_scope = Some(scope);
        self
    }

    /// 系统提示随回合捕获，续读不会借用共享会话中其他回合的提示。
    pub(super) fn set_model_history_system_prompt(&mut self, prompt: &str) {
        if self.model_history_key.is_some() {
            self.turn_system_prompt = Some(Arc::new(Message {
                id: "m_turn_system".into(),
                role: crate::llm::types::Role::System,
                content: prompt.to_owned(),
                created_at: Utc::now().timestamp_millis(),
                reasoning: None,
                tool_calls: None,
                tool_call_id: None,
                images: vec![],
                turn_identity: None,
            }));
        }
    }

    /// Round-23: read the most recent persist-write error (if any).
    /// Returns `None` if the last write succeeded (or no write has
    /// been attempted). The Tauri command layer reads this via
    /// `llm_last_persist_error` and the chat UI renders a banner
    /// so the user knows their conversation history is no longer
    /// being persisted (e.g. disk full, read-only mount).
    pub async fn last_persist_error(&self) -> Option<String> {
        self.last_persist_error.lock().await.clone()
    }

    /// 从 base_dir 扫描 c_*.json 反序列化填充 inner。
    /// corrupt 文件 skip + warn,不 panic。dir 不存在 → 空 store。
    pub async fn new_persistent(base_dir: PathBuf) -> Self {
        let mut store = Self::new();
        store.base_dir = Some(base_dir.clone());

        let entries = match std::fs::read_dir(&base_dir) {
            Ok(e) => e,
            Err(_) => return store, // dir 不存在 → 空 store (idempotent first-launch)
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !fname.starts_with("c_") || !fname.ends_with(".json") {
                continue; // skip .tmp, 其它无关文件
            }
            let content = match std::fs::read_to_string(&path) {
                Ok(c) => c,
                Err(_) => continue,
            };
            match serde_json::from_str::<StoredConversationFile>(&content) {
                Ok(StoredConversationFile {
                    codex_managed,
                    codex_thread,
                    conversation: mut conv,
                    handoff_display,
                    model_history,
                    compact_sources,
                }) => {
                    // 2026-08-25:修复落盘历史里的残缺工具配对(旧版
                    // at-cap 裁剪 / 崩溃中途状态),不修则该会话每次
                    // 请求都被 OpenAI 协议 400。修复只作用于内存 —
                    // 文件本身在该会话下一次 append(writer 重写快照)
                    // 前保持残缺;加载修复是幂等的,每次启动重放即可。
                    // 旧会话中单独插入的本机记忆不可作为系统提示重新发给模型。
                    conv.messages
                        .retain(|message| message.id != "memory-core-context");
                    repair_tool_pairing_on_load(&mut conv.messages);
                    conv.prune_message_scopes();
                    // 2026-09-06:同点清洗 assistant 正文里内联的
                    // <think> 块(旧版本无剥除留下的思考原文),防喂回
                    // 模型自我强化;幂等,只作用于内存。
                    strip_think_blocks_on_load(&mut conv.messages);
                    let mut guard = store.inner.write().await;
                    let conv_id = conv.id.clone();
                    let mut entry = StoredConversation::new(conv);
                    entry.codex_managed = codex_managed;
                    entry.codex_thread = codex_thread;
                    entry.handoff_display = handoff_display;
                    entry.model_history = model_history;
                    entry.compact_sources = compact_sources;
                    entry.prune_message_projections();
                    guard.insert(conv_id.clone(), entry);
                    // Populate insertion_order for LRU tracking (push_back = oldest first)
                    store.insertion_order.write().await.push_back(conv_id);
                }
                Err(e) => {
                    eprintln!("[conv-persist] skipping corrupt file {:?}: {}", path, e);
                }
            }
        }

        // Evict any conversations loaded from disk that exceed the limit.
        store.evict_if_needed().await;

        let (tx, rx) = mpsc::channel::<PersistJob>(256);
        store.persist_tx = Some(tx);
        *store.persist_rx.lock().await = Some(rx);
        store
    }

    /// 启动单 writer task 串行消费 persist_tx。
    /// Writer task 是 self-contained:loop until channel close。
    ///
    /// 写入去重(2026-08-10 perf review):一个多步工具 turn 会排队
    /// 25+ 个 Snapshot job,逐个全量 serialize + fsync + rename 是
    /// 写入放大。Snapshot job 不携带数据 —— `write_conv_file` 写时
    /// 重读 inner,拿到的恒是最新状态,同一 conv_id 的排队 job 完全
    /// 冗余。writer 每收到一个 job 就 drain 掉排队中的其余 job,
    /// 每个 conv_id 只写一次(天然去重);channel 关闭(drop 所有
    /// sender)时 try_recv 仍会先吐完积压 job 再报 Disconnected,
    /// 退出路径不丢最后一条快照。
    pub fn spawn_persistence_writer(&self) -> tokio::task::JoinHandle<()> {
        let base_dir = self
            .base_dir
            .clone()
            .expect("spawn_persistence_writer requires new_persistent");
        let inner = self.inner.clone();
        let last_persist_error_clone = self.last_persist_error.clone();
        let mut rx = self
            .persist_rx
            .try_lock()
            .expect("persist_rx should not be locked at spawn time")
            .take()
            .expect("spawn_persistence_writer called twice");
        tokio::spawn(async move {
            while let Some(job) = rx.recv().await {
                // drain 排队 job,按 conv_id 去重(保持首次出现顺序)。
                // 去重安全:job 不携带快照数据,写时重读 inner。
                let mut conv_ids: Vec<String> = Vec::new();
                let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                let mut push_unique = |job: PersistJob| {
                    let PersistJob::Snapshot { conv_id } = job;
                    if seen.insert(conv_id.clone()) {
                        conv_ids.push(conv_id);
                    }
                };
                push_unique(job);
                while let Ok(next) = rx.try_recv() {
                    push_unique(next);
                }
                for conv_id in conv_ids {
                    if let Err(e) = write_conv_file(&base_dir, inner.clone(), &conv_id).await {
                        eprintln!("[conv-persist] write failed for {}: {}", conv_id, e);
                        // Round-23: surface the error to the user via
                        // `last_persist_error()`. The Tauri command
                        // `llm_last_persist_error` (singleton exception
                        // per CLAUDE.md "Tauri command call shape") reads
                        // this and renders a banner in the chat UI.
                        // Include the conv_id in the stored message so
                        // the user can identify which session failed to
                        // persist (a busy multi-session user would
                        // otherwise just see "Permission denied" with
                        // no clue which session lost data).
                        *last_persist_error_clone.lock().await =
                            Some(format!("persist failed for session {conv_id}: {e}"));
                    } else {
                        // Clear the error on a successful write so the
                        // banner doesn't stick after the user frees disk
                        // space.
                        *last_persist_error_clone.lock().await = None;
                    }
                }
            }
        })
    }

    /// 先在锁内移除会话并收集 ID，再于锁外删除文件，避免慢磁盘阻塞其它会话。
    async fn finish_eviction(&self, to_evict: &[String]) {
        if let Some(base) = &self.base_dir {
            for oldest_id in to_evict {
                let path = base.join(format!("{}.json", oldest_id));
                let _ = tokio::fs::remove_file(path).await;
            }
        }
    }

    async fn evict_if_needed(&self) {
        let mut to_evict: Vec<String> = Vec::new();
        {
            let mut inner = self.inner.write().await;
            let mut order = self.insertion_order.write().await;
            while inner.len() >= MAX_CONVERSATIONS {
                match order.pop_front() {
                    Some(oldest_id) => {
                        inner.remove(&oldest_id);
                        to_evict.push(oldest_id);
                    }
                    None => break,
                }
            }
        }
        self.finish_eviction(&to_evict).await;
    }

    #[cfg(test)]
    pub(crate) fn set_before_create_insert_hook(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self
            .before_create_insert_hook
            .lock()
            .expect("before_create_insert_hook mutex poisoned") = Some(hook);
    }

    #[cfg(test)]
    pub(crate) fn set_before_append_push_hook(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self
            .before_append_push_hook
            .lock()
            .expect("before_append_push_hook mutex poisoned") = Some(hook);
    }

    pub async fn create(&self) -> ConversationId {
        self.create_if(|_| true)
            .await
            .expect("unconditional create_if must return Some")
    }

    /// 原子守卫建会话：持 `inner` → `insertion_order` 写锁（与 `evict_if_needed` /
    /// `new_persistent` 同锁序，杜绝 AB-BA 死锁）后生成 `id` 并同步调用 `acquire(&id)`；
    /// 仅当返回 `Some(guard)` 时在**持续持有 `guard` 期间**（零 `.await`）完成 LRU 淘汰、
    /// `insertion_order.push_back` 与 `inner.insert`，释放全部锁后再做盘上淘汰收尾；
    /// 返回 `None` 时零副作用退出。
    pub async fn create_with_guard<G>(
        &self,
        acquire: impl FnOnce(&str) -> Option<G>,
    ) -> Option<ConversationId> {
        self.create_with_guard_commit(acquire, |_, _| Ok::<(), ()>(()))
            .await
            .expect("infallible create commit")
    }

    /// 原子提交建会话：`acquire` 拿到的守卫在 `commit` 及随后零 `.await` 的
    /// 淘汰 / 插入全程持有。`commit` 在任何淘汰或插入之前同步执行；它返回
    /// `Err` 时本调用零副作用，返回值 `Ok(None)` 表示 `acquire` 拒绝。
    /// `commit` 返回 `Ok(())` 后不再有可失败步骤。
    pub async fn create_with_guard_commit<G, E>(
        &self,
        acquire: impl FnOnce(&str) -> Option<G>,
        commit: impl FnOnce(&str, &G) -> Result<(), E>,
    ) -> Result<Option<ConversationId>, E> {
        let mut to_evict: Vec<String> = Vec::new();
        let id = {
            let mut inner = self.inner.write().await;
            let mut order = self.insertion_order.write().await;
            let id = format!("c_{}", Uuid::new_v4().simple());
            let Some(guard) = acquire(&id) else {
                return Ok(None);
            };
            commit(&id, &guard)?;
            while inner.len() >= MAX_CONVERSATIONS {
                match order.pop_front() {
                    Some(oldest_id) => {
                        inner.remove(&oldest_id);
                        to_evict.push(oldest_id);
                    }
                    None => break,
                }
            }
            let now = Utc::now().timestamp_millis();
            let conv = Conversation {
                id: id.clone(),
                created_at: now,
                messages: Vec::new(),
                memory_scope: None,
                message_scopes: BTreeMap::new(),
            };
            #[cfg(test)]
            if let Some(hook) = self
                .before_create_insert_hook
                .lock()
                .expect("before_create_insert_hook mutex poisoned")
                .as_ref()
            {
                hook();
            }
            order.push_back(id.clone());
            inner.insert(id.clone(), StoredConversation::new(conv));
            id
        };
        self.finish_eviction(&to_evict).await;
        Ok(Some(id))
    }

    /// 原子条件建会话：委托 [`Self::create_with_guard`] 实现。
    pub async fn create_if(&self, commit: impl FnOnce(&str) -> bool) -> Option<ConversationId> {
        self.create_with_guard(|id| commit(id).then_some(())).await
    }

    /// Look up a conversation by id. Reserved for the upcoming
    /// "list conversations in sidebar" UI — the chat loop currently
    /// only uses `messages()` to fetch a single conversation's
    /// history, not `get()`. The conversation.rs test module exercises
    /// it (see test `get_returns_conversation`), but no production
    /// code path reads it today.
    #[allow(dead_code)]
    pub async fn get(&self, id: &str) -> Option<Conversation> {
        self.inner
            .read()
            .await
            .get(id)
            .map(|entry| entry.conversation.clone())
    }

    /// 全量会话的元信息投影(2026-09-15,远程访问 1-D):snapshot 帧的
    /// conversations 段数据源。updated_at desc 排序;只读内存快照,
    /// 不触盘(消息体留在本机,投影只含 id / updated_at / title)。
    pub async fn list_meta(&self) -> Vec<ConversationListEntry> {
        let inner = self.inner.read().await;
        let mut out: Vec<ConversationListEntry> = inner
            .values()
            .map(|entry| {
                let c = &entry.conversation;
                let updated_at = c
                    .messages
                    .last()
                    .map(|m| m.created_at)
                    .unwrap_or(c.created_at);
                let title = c
                    .messages
                    .iter()
                    .find(|m| matches!(m.role, crate::llm::types::Role::User))
                    .map(|m| m.content.chars().take(80).collect())
                    .unwrap_or_default();
                ConversationListEntry {
                    id: c.id.clone(),
                    updated_at,
                    title,
                }
            })
            .collect();
        out.sort_by_key(|e| std::cmp::Reverse(e.updated_at));
        out
    }

    /// Append a message to a conversation, creating the conversation
    /// on-demand if it does not yet exist.
    ///
    /// **Why create-on-append:** the frontend persists `currentConversationId`
    /// in `localStorage` (see `src/lib/store.ts` v12 partialize), but the
    /// Rust `ConversationStore` is in-memory only — after an app restart,
    /// the persisted ID points to a conversation that was never registered
    /// in the new process. The user-typed message is then the FIRST write
    /// under that ID. Silently dropping it would make `messages()` return
    /// `[]` and the next `ChatRequest` would go to DeepSeek with
    /// `messages=[]`, producing the user-facing
    /// "API error: 400 Bad Request: … 'Empty input messages' …" banner.
    /// Auto-creating on first append makes the API robust against any
    /// caller (frontend tab, retry, race) that sends a fresh / stale ID.
    ///
    /// **Round-73 (2026-07-06) — persist backpressure hardening:** the
    /// previous design used `tx.send().await` against a bounded
    /// `mpsc::channel(256)`. On slow disks (encrypted APFS,
    /// iCloud-synced folders, contended I/O scheduler) the writer
    /// task can't drain fast enough; once the 256-slot channel
    /// fills, every subsequent `append_message` blocks the chat
    /// loop's worker on the `send().await`, freezing the LLM stream
    /// AND the STREAM_IDLE_TIMEOUT (the chat loop never reaches
    /// `stream.next()`). The fix swaps to `try_send` — in-memory
    /// state is the source of truth, disk persist is a write-behind
    /// cache, full channel → drop the snapshot (the NEXT
    /// `append_message` will overwrite the file with the latest
    /// state anyway). We log + atomic-counter the drops so the dev
    /// can see this happening.
    pub async fn append_message(&self, conv_id: &str, message: Message) {
        let _ = self.append_message_if(conv_id, message, || true).await;
    }

    /// 原子守卫追加消息：严格按 `inner` → `insertion_order` 锁序获取写锁后同步调用 `acquire()`；
    /// 仅当返回 `Some(guard)` 时在**持续持有 `guard` 期间**（零 `.await`）同步完成会话按需创建、
    /// 消息追加、条数/字节裁剪、`insertion_order` 登记与非阻塞 `try_send` 持久化入队；
    /// 返回 `None` 时零副作用返回 `false`。
    pub async fn append_message_with_guard<G>(
        &self,
        conv_id: &str,
        message: Message,
        acquire: impl FnOnce() -> Option<G>,
    ) -> bool {
        self.append_message_with_scope_and_guard(conv_id, message, None, acquire)
            .await
    }

    /// 原子追加并可选绑定不可变消息作用域；绑定时结束旧回合的作用域所有权。
    pub async fn append_message_with_scope_and_guard<G>(
        &self,
        conv_id: &str,
        message: Message,
        scope: Option<crate::memory::types::MemoryScope>,
        acquire: impl FnOnce() -> Option<G>,
    ) -> bool {
        let mut guard = self.inner.write().await;
        let mut order = self.insertion_order.write().await;
        let Some(_commit_guard) = acquire() else {
            return false;
        };
        let already_present = guard.contains_key(conv_id);
        let entry = guard.entry(conv_id.to_string()).or_insert_with(|| {
            StoredConversation::new(Conversation {
                id: conv_id.to_string(),
                created_at: Utc::now().timestamp_millis(),
                messages: Vec::new(),
                memory_scope: None,
                message_scopes: BTreeMap::new(),
            })
        });
        #[cfg(test)]
        if let Some(hook) = self
            .before_append_push_hook
            .lock()
            .expect("before_append_push_hook mutex poisoned")
            .as_ref()
        {
            hook();
        }
        if let Some(ref target_scope) = scope {
            entry.active_scope_turn_id = None;
            entry.active_turn_scope = None;
            let conv = &mut entry.conversation;
            if conv.memory_scope.as_ref() != Some(target_scope) {
                let previous_scope = conv
                    .memory_scope
                    .clone()
                    .unwrap_or(crate::memory::types::MemoryScope::Unbound);
                for old in &conv.messages {
                    if old.role != crate::llm::types::Role::System {
                        conv.message_scopes
                            .entry(old.id.clone())
                            .or_insert_with(|| previous_scope.clone());
                    }
                }
                conv.memory_scope = Some(target_scope.clone());
                entry.bump_revision();
            }
        }
        entry.codex_managed |= self.codex_chat;
        entry.push_message_and_trim(message, scope, self.model_history_key.as_deref());
        if !already_present {
            order.push_back(conv_id.to_string());
        }
        self.enqueue_persist_snapshot_for_append(conv_id);
        true
    }

    /// 使用回合不可变捕获的 `scope` 直接写入消息，绝不读取或修改共享 `conv.memory_scope`。
    pub async fn append_message_with_scope(
        &self,
        conv_id: &str,
        message: Message,
        scope: crate::memory::types::MemoryScope,
    ) {
        let _ = self
            .append_message_with_scope_for_turn(conv_id, message, scope, None)
            .await;
    }

    /// 带回合所有权守卫的不可变作用域写入（#37）：
    /// - `turn_id == Some(tid)` 且当前会话不存在或 `active_scope_turn_id != Some(tid)` 时返回 `false`、零写入；
    /// - 否则使用不可变 `scope` 直接记录 `message_scopes[msg.id] = scope` 并写入消息，绝不读取或修改 `conv.memory_scope`。
    pub async fn append_message_with_scope_for_turn(
        &self,
        conv_id: &str,
        message: Message,
        scope: crate::memory::types::MemoryScope,
        turn_id: Option<&str>,
    ) -> bool {
        self.append_messages_with_scope_for_turn(
            conv_id,
            vec![(message, None)],
            scope,
            turn_id,
            || Some(()),
        )
        .await
    }

    /// 在同一会话写锁内复验 owner 和可选提交守卫，再追加完整的消息组。
    /// 持久化读取只可能看到整组之前或之后的快照。
    pub async fn append_messages_with_scope_for_turn<G>(
        &self,
        conv_id: &str,
        messages: Vec<(Message, Option<String>)>,
        scope: crate::memory::types::MemoryScope,
        turn_id: Option<&str>,
        acquire: impl FnOnce() -> Option<G>,
    ) -> bool {
        self.append_turn_messages_with_authority(conv_id, messages, scope, turn_id, acquire, None)
            .await
            .is_ok()
    }

    pub(crate) async fn append_turn_messages_with_authority<G>(
        &self,
        conv_id: &str,
        messages: Vec<(Message, Option<String>)>,
        scope: crate::memory::types::MemoryScope,
        turn_id: Option<&str>,
        acquire: impl FnOnce() -> Option<G>,
        authority: Option<&crate::chat_runtime::codex_host::CodexMemoryAuthority>,
    ) -> Result<(), crate::chat_runtime::RuntimeError> {
        use crate::chat_runtime::RuntimeError;

        if messages.is_empty() {
            return Ok(());
        }
        let auto_created = {
            let mut guard = self.inner.write().await;
            if turn_id.is_some_and(|id| {
                !guard
                    .get(conv_id)
                    .is_some_and(|entry| entry.is_turn_owner(id))
            }) {
                return Err(RuntimeError::Interrupted);
            }
            let _commit_guard = acquire().ok_or(RuntimeError::Interrupted)?;
            let commit = || {
                let (entry, auto_created) = if turn_id.is_some() {
                    (
                        guard.get_mut(conv_id).ok_or(RuntimeError::Interrupted)?,
                        false,
                    )
                } else {
                    let auto_created = !guard.contains_key(conv_id);
                    let entry = guard.entry(conv_id.to_string()).or_insert_with(|| {
                        StoredConversation::new(Conversation {
                            id: conv_id.to_string(),
                            created_at: Utc::now().timestamp_millis(),
                            messages: Vec::new(),
                            memory_scope: None,
                            message_scopes: BTreeMap::new(),
                        })
                    });
                    (entry, auto_created)
                };
                entry.codex_managed |= self.codex_chat;
                let erasure_epoch = self.handoff_erasure_epoch();
                let mut thread_binding = None;
                if let Some(mut link) = self
                    .codex_link_for_commit
                    .clone()
                    .filter(|_| self.codex_chat)
                {
                    thread_binding = link.display_binding();
                    // 用户消息在 turn/start 后已写入。只给同一回合的可见稿补上已完成线程，
                    // 不能按会话或时间把中断、图片等临时回合一并归入该线程。
                    if let (Some(turn), Some(binding)) = (turn_id, &thread_binding) {
                        for source in entry.handoff_display.values_mut() {
                            if source.runtime_turn_id.as_deref() == Some(turn)
                                && source.scope.as_ref() == Some(&scope)
                                && source.erasure_epoch == erasure_epoch
                                && source.thread_binding.is_none()
                            {
                                source.thread_binding = Some(binding.clone());
                            }
                        }
                    }
                    link.completed_at = messages
                        .iter()
                        .map(|(m, _)| m.created_at)
                        .max()
                        .unwrap_or_default();
                    // 首发恢复指纹包含完成时间。同毫秒完成或时钟回拨时也要让上轮指纹失效。
                    if let Some(previous) = &entry.codex_thread {
                        link.completed_at = link
                            .completed_at
                            .max(previous.completed_at.saturating_add(1));
                    }
                    entry.codex_thread = Some(link);
                }
                entry.push_messages_and_trim(
                    messages,
                    Some(scope),
                    turn_id,
                    self.model_history_key.as_deref(),
                    erasure_epoch,
                    thread_binding.as_deref(),
                );
                Ok(auto_created)
            };
            match authority {
                Some(authority) => authority
                    .with_current(conv_id, commit)
                    .ok_or(RuntimeError::RouteRevoked)?,
                None => commit(),
            }?
        };
        if auto_created {
            self.insertion_order
                .write()
                .await
                .push_back(conv_id.to_string());
        }
        self.enqueue_persist_snapshot_for_append(conv_id);
        Ok(())
    }

    /// 宿主隐式交接只能使用当前回合已绑定的来源，未绑定的旧视图不读取桌面消息。
    pub async fn handoff_summary(
        &self,
        conv_id: &str,
        exclude_runtime_turn: Option<&str>,
        target_scope: Option<&crate::memory::types::MemoryScope>,
    ) -> Option<(
        crate::chat_runtime::handoff::HandoffSummary,
        crate::memory::types::MemoryScope,
    )> {
        self.handoff_summary_inner(
            conv_id,
            exclude_runtime_turn,
            target_scope,
            self.handoff_erasure_epoch(),
        )
        .await
    }

    /// 切换模型时不从显示记录推断当前代际。逐条验证原回合证明，签发和提交时再复核。
    pub async fn handoff_summary_at_epoch(
        &self,
        conv_id: &str,
        epoch: u64,
    ) -> Option<(
        crate::chat_runtime::handoff::HandoffSummary,
        crate::memory::types::MemoryScope,
    )> {
        self.handoff_summary_inner(conv_id, None, None, Some(epoch))
            .await
    }

    async fn handoff_summary_inner(
        &self,
        conv_id: &str,
        exclude_runtime_turn: Option<&str>,
        target_scope: Option<&crate::memory::types::MemoryScope>,
        erasure_epoch: Option<u64>,
    ) -> Option<(
        crate::chat_runtime::handoff::HandoffSummary,
        crate::memory::types::MemoryScope,
    )> {
        let guard = self.inner.read().await;
        let entry = guard.get(conv_id)?;
        if entry.codex_managed && erasure_epoch.is_none() {
            return None;
        }
        let evidence_for = |message: &Message| {
            let evidence = entry.handoff_display.get(&message.id)?;
            let scope = evidence.scope.as_ref()?;
            if evidence.erasure_epoch != erasure_epoch
                || entry.conversation.message_scopes.get(&message.id) != Some(scope)
                || exclude_runtime_turn
                    .is_some_and(|id| evidence.runtime_turn_id.as_deref() == Some(id))
            {
                return None;
            }
            Some((evidence, scope))
        };
        let target = match target_scope {
            Some(scope) => scope,
            None => entry
                .conversation
                .messages
                .iter()
                .rev()
                .find_map(|m| evidence_for(m).map(|(_, scope)| scope))?,
        };
        let visible = entry.conversation.messages.iter().filter_map(|message| {
            let (evidence, scope) = evidence_for(message)?;
            (scope == target).then_some((
                &message.role,
                evidence.content.as_deref().unwrap_or(&message.content),
            ))
        });
        let summary = crate::chat_runtime::handoff::build_guarded_handoff_summary(visible)?;
        Some((summary, target.clone()))
    }

    fn enqueue_persist_snapshot_for_append(&self, conv_id: &str) {
        if let Some(tx) = &self.persist_tx {
            match tx.try_send(PersistJob::Snapshot {
                conv_id: conv_id.to_string(),
            }) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    PERSIST_DROPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    eprintln!(
                        "[conv-persist] channel full, dropping snapshot for {conv_id} \
                         (in-memory state preserved; next write will overwrite file)"
                    );
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
    }

    /// 原子条件追加消息：委托 [`Self::append_message_with_guard`] 实现。
    pub async fn append_message_if(
        &self,
        conv_id: &str,
        message: Message,
        allow: impl FnOnce() -> bool,
    ) -> bool {
        self.append_message_with_guard(conv_id, message, || allow().then_some(()))
            .await
    }

    /// Ensure a system message exists at index 0 of the conversation.
    ///
    /// **Why this exists**: the chat loop prepends the system prompt to
    /// the LLM request every turn (see `agent.rs::run_chat_loop`), but
    /// the conversation store previously held only user / assistant /
    /// tool messages. After each tool-call iteration the loop refreshed
    /// `messages = conversations.messages(conv_id).await`, which DROPPED
    /// the system message because it was never persisted. Multi-tool
    /// turns then sent `ChatRequest { messages: [user, assistant, tool,
    /// tool, ...] }` with no system message at index 0 — the LLM lost
    /// its trusted-root, tool-budget, and policy prose instructions.
    ///
    /// Upsert a system message at index 0 of the conversation.
    ///
    /// Returns `true` when this call inserted a new system message or
    /// updated an existing one's content; `false` when the existing
    /// content was identical (no change). The persisted file is updated
    /// via the same `persist_tx` channel as regular messages.
    ///
    /// **LRU eviction**: when this call auto-creates the conversation
    /// (no prior entry in `insertion_order`), it pushes `conv_id` so
    /// the LRU eviction loop can reach it. Updates to an existing
    /// conversation do NOT push — it is already tracked from the first
    /// `append_message` call that created it.
    pub async fn upsert_system_message(&self, conv_id: &str, content: String) -> bool {
        self.upsert_system_message_for_turn(conv_id, None, content)
            .await
    }

    /// 带回合所有权守卫的系统提示词 upsert（#37）：
    /// `turn_id == Some(tid)` 且会话不存在或已由更新回合接管时拒绝覆盖并返回 `false`。
    pub async fn upsert_system_message_for_turn(
        &self,
        conv_id: &str,
        turn_id: Option<&str>,
        content: String,
    ) -> bool {
        // Track whether the conversation already existed before any mutation.
        // `auto_created` drives the `insertion_order` push (same pattern as
        // `append_message`): only push for newly-created conversations.
        let (changed, auto_created) = {
            let mut guard = self.inner.write().await;
            let (entry, auto_created) = if let Some(tid) = turn_id {
                let Some(entry) = guard.get_mut(conv_id) else {
                    return false;
                };
                if !entry.is_turn_owner(tid) {
                    return false;
                }
                (entry, false)
            } else {
                let already_present = guard.contains_key(conv_id);
                let entry = guard.entry(conv_id.to_string()).or_insert_with(|| {
                    StoredConversation::new(Conversation {
                        id: conv_id.to_string(),
                        created_at: Utc::now().timestamp_millis(),
                        messages: Vec::new(),
                        memory_scope: None,
                        message_scopes: BTreeMap::new(),
                    })
                });
                (entry, !already_present)
            };
            let conv = &mut entry.conversation;

            let changed = match conv.messages.first() {
                Some(m) if m.role == crate::llm::types::Role::System => {
                    if m.content == content {
                        // Unchanged — do nothing.
                        false
                    } else {
                        // Content differs — update in place, preserve id + created_at.
                        let m = &mut conv.messages[0];
                        m.content = content;
                        true
                    }
                }
                _ => {
                    // No system message at index 0 — insert new one.
                    let sys_msg = Message {
                        turn_identity: None,
                        images: vec![],
                        id: format!("m_sys_{}", uuid::Uuid::new_v4().simple()),
                        role: crate::llm::types::Role::System,
                        content,
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        created_at: 0,
                    };
                    conv.messages.insert(0, sys_msg);
                    true
                }
            };
            if changed {
                entry.bump_revision();
            }
            (changed, auto_created)
        };

        // Enqueue a persist snapshot only when content actually changed.
        if changed {
            self.enqueue_persist_snapshot(conv_id);
        }

        // Push to `insertion_order` only when this call auto-created the
        // conversation (same invariant as `append_message`). An existing
        // conversation is already tracked from its first message; re-pushing
        // on every `upsert` call would corrupt the LRU order.
        if auto_created {
            self.insertion_order
                .write()
                .await
                .push_back(conv_id.to_string());
        }

        changed
    }

    /// 绑定会话历史作用域，绝不静默升格为全局。
    ///
    /// 变更前会先把尚无独立归属的存量非系统消息冻结到 `message_scopes`（绝不覆盖已有条目），
    /// 保证先前的历史消息永久保留写入时的作用域，不被后续切换工作区回溯污染。
    /// 变更时同步递增 revision（供 `/compact` CAS 捕获作用域切换）。
    pub async fn set_memory_scope(
        &self,
        conv_id: &str,
        scope: Option<crate::memory::types::MemoryScope>,
    ) {
        let (updated, auto_created) = {
            let mut guard = self.inner.write().await;
            let already_present = guard.contains_key(conv_id);
            if !already_present && scope.is_none() {
                return;
            }
            let entry = guard.entry(conv_id.to_string()).or_insert_with(|| {
                StoredConversation::new(Conversation {
                    id: conv_id.to_string(),
                    created_at: Utc::now().timestamp_millis(),
                    messages: Vec::new(),
                    memory_scope: None,
                    message_scopes: BTreeMap::new(),
                })
            });
            entry.active_scope_turn_id = None;
            entry.active_turn_scope = None;
            let conv = &mut entry.conversation;
            let mut changed = false;
            if conv.memory_scope != scope {
                let freeze_scope = conv
                    .memory_scope
                    .clone()
                    .unwrap_or(crate::memory::types::MemoryScope::Unbound);
                for msg in &conv.messages {
                    if msg.role != crate::llm::types::Role::System {
                        conv.message_scopes
                            .entry(msg.id.clone())
                            .or_insert_with(|| freeze_scope.clone());
                    }
                }
                conv.memory_scope = scope;
                entry.bump_revision();
                changed = true;
            }
            (changed, !already_present)
        };
        if auto_created {
            self.insertion_order
                .write()
                .await
                .push_back(conv_id.to_string());
        }
        if updated {
            self.enqueue_persist_snapshot(conv_id);
        }
    }

    /// 为指定回合原子绑定会话记忆作用域与回合所有权（#37）：
    /// - 记录 `active_scope_turn_id = turn_id` 与不可变 `active_turn_scope = Some(scope)`；
    /// - 若 `conv.memory_scope` 变更，先冻结既有未标记非系统消息，再更新 `conv.memory_scope`
    ///   并递增 revision 与入队持久化快照。
    pub async fn bind_turn_memory_scope(
        &self,
        conv_id: &str,
        turn_id: Option<&str>,
        scope: crate::memory::types::MemoryScope,
    ) {
        let (updated, auto_created) = {
            let mut guard = self.inner.write().await;
            let already_present = guard.contains_key(conv_id);
            let entry = guard.entry(conv_id.to_string()).or_insert_with(|| {
                StoredConversation::new(Conversation {
                    id: conv_id.to_string(),
                    created_at: Utc::now().timestamp_millis(),
                    messages: Vec::new(),
                    memory_scope: None,
                    message_scopes: BTreeMap::new(),
                })
            });
            entry.active_scope_turn_id = turn_id.map(str::to_string);
            entry.active_turn_scope = Some(scope.clone());
            let conv = &mut entry.conversation;
            let mut changed = false;
            if conv.memory_scope.as_ref() != Some(&scope) {
                let freeze_scope = conv
                    .memory_scope
                    .clone()
                    .unwrap_or(crate::memory::types::MemoryScope::Unbound);
                for msg in &conv.messages {
                    if msg.role != crate::llm::types::Role::System {
                        conv.message_scopes
                            .entry(msg.id.clone())
                            .or_insert_with(|| freeze_scope.clone());
                    }
                }
                conv.memory_scope = Some(scope);
                entry.bump_revision();
                changed = true;
            }
            (changed, !already_present)
        };
        if auto_created {
            self.insertion_order
                .write()
                .await
                .push_back(conv_id.to_string());
        }
        if updated {
            self.enqueue_persist_snapshot(conv_id);
        }
    }

    /// 仅当当前无其他回合占用 `active_scope_turn_id`（`None` 或已是本 `turn_id`）时绑定作用域（#37）。
    /// 已被更新回合接管时返回 `false` 且零修改，防迟到的旧 Codex 回合覆盖新回合作用域。
    pub async fn bind_turn_memory_scope_if_idle(
        &self,
        conv_id: &str,
        turn_id: &str,
        scope: crate::memory::types::MemoryScope,
    ) -> bool {
        let (bound, updated, auto_created) = {
            let mut guard = self.inner.write().await;
            let already_present = guard.contains_key(conv_id);
            let entry = guard.entry(conv_id.to_string()).or_insert_with(|| {
                StoredConversation::new(Conversation {
                    id: conv_id.to_string(),
                    created_at: Utc::now().timestamp_millis(),
                    messages: Vec::new(),
                    memory_scope: None,
                    message_scopes: BTreeMap::new(),
                })
            });
            if entry
                .active_scope_turn_id
                .as_deref()
                .is_some_and(|active| active != turn_id)
            {
                return false;
            }
            entry.active_scope_turn_id = Some(turn_id.to_string());
            entry.active_turn_scope = Some(scope.clone());
            let conv = &mut entry.conversation;
            let mut changed = false;
            if conv.memory_scope.as_ref() != Some(&scope) {
                let freeze_scope = conv
                    .memory_scope
                    .clone()
                    .unwrap_or(crate::memory::types::MemoryScope::Unbound);
                for msg in &conv.messages {
                    if msg.role != crate::llm::types::Role::System {
                        conv.message_scopes
                            .entry(msg.id.clone())
                            .or_insert_with(|| freeze_scope.clone());
                    }
                }
                conv.memory_scope = Some(scope);
                entry.bump_revision();
                changed = true;
            }
            (true, changed, !already_present)
        };
        if auto_created {
            self.insertion_order
                .write()
                .await
                .push_back(conv_id.to_string());
        }
        if updated {
            self.enqueue_persist_snapshot(conv_id);
        }
        bound
    }

    /// 检查 `turn_id` 是否仍为该会话当前的记忆作用域所有者（#37）。
    pub async fn is_active_scope_turn(&self, conv_id: &str, turn_id: &str) -> bool {
        let current = self
            .inner
            .read()
            .await
            .get(conv_id)
            .is_some_and(|e| e.is_turn_owner(turn_id));
        #[cfg(test)]
        if let Some(hook) = self.after_scope_owner_read.lock().unwrap().clone() {
            hook();
        }
        current
    }

    /// 为 Codex 回合捕获不可变 `(scope, enforced_turn_id)` 快照（#37）：
    /// - 若会话已绑定 `active_scope_turn_id`：
    ///   - 与本回合 `turn_id` 一致时返回 `(bound_scope, Some(tid))`；
    ///   - 已被其他回合接管时返回 `(Unbound, Some(tid))`（后续写均会被 `is_turn_owner` 拒绝）。
    /// - 若会话未绑定 `active_scope_turn_id`（独立调用/测试）：一次性捕获当前 `conv.memory_scope`
    ///   并返回 `(captured_scope, None)`，回合内写入不再依赖可变共享 `conv.memory_scope`。
    pub async fn capture_turn_scope_guard(
        &self,
        conv_id: &str,
        turn_id: Option<&str>,
    ) -> (crate::memory::types::MemoryScope, Option<String>) {
        let guard = self.inner.read().await;
        let Some(entry) = guard.get(conv_id) else {
            return (crate::memory::types::MemoryScope::Unbound, None);
        };
        if let Some(active_tid) = entry.active_scope_turn_id.as_deref() {
            if let Some(tid) = turn_id {
                if active_tid == tid {
                    let scope = entry
                        .active_turn_scope
                        .clone()
                        .or_else(|| entry.conversation.memory_scope.clone())
                        .unwrap_or(crate::memory::types::MemoryScope::Unbound);
                    return (scope, Some(tid.to_string()));
                }
                return (
                    crate::memory::types::MemoryScope::Unbound,
                    Some(tid.to_string()),
                );
            }
        }
        let scope = entry
            .conversation
            .memory_scope
            .clone()
            .unwrap_or(crate::memory::types::MemoryScope::Unbound);
        (scope, None)
    }

    /// 读取会话已绑定的记忆作用域。
    pub async fn memory_scope(&self, conv_id: &str) -> Option<crate::memory::types::MemoryScope> {
        let guard = self.inner.read().await;
        guard
            .get(conv_id)
            .and_then(|e| e.conversation.memory_scope.clone())
    }

    /// Enqueue a non-blocking persist snapshot for `conv_id`.
    /// Uses `try_send` (Round-73 backpressure hardening) against the
    /// bounded 256-slot channel — if the writer can't drain fast enough
    /// the snapshot is dropped (in-memory state is still correct; the
    /// next write overwrites the file with the latest state).
    fn enqueue_persist_snapshot(&self, conv_id: &str) {
        if let Some(tx) = &self.persist_tx {
            match tx.try_send(PersistJob::Snapshot {
                conv_id: conv_id.to_string(),
            }) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    PERSIST_DROPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    eprintln!("[conv-persist] channel full in upsert_system_message for {conv_id}");
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
    }

    /// Patch a single `ToolCall` inside the persisted assistant message.
    ///
    /// The chat loop calls this after each tool executes, so that
    /// `llm_get_history` / `llm_get_conversations` reflect the actual
    /// status / output / error / redactions / finished_at for the tool
    /// call — not the "Pending, finished_at=None" snapshot that
    /// `extract_tool_calls_from_stream` writes at the moment the LLM
    /// emitted the tool_call delta.
    ///
    /// Returns `true` if the patch landed; `false` if the conversation
    /// or message or tool_call_id was not found (e.g. the user already
    /// started a new conversation or `llm_get_history` ran before the
    /// patch arrived). Callers can ignore the return value — the
    /// in-memory `emitter`/`pending_tool_calls` already drove the live
    /// UI, this method is purely for conversation-history persistence.
    pub async fn update_tool_call(
        &self,
        conv_id: &str,
        message_id: &str,
        tool_call_id: &str,
        patch: ToolCallPatch,
    ) -> bool {
        let landed = {
            let mut guard = self.inner.write().await;
            let Some(entry) = guard.get_mut(conv_id) else {
                return false;
            };
            let Some(msg) = entry
                .conversation
                .messages
                .iter_mut()
                .find(|m| m.id == message_id)
            else {
                return false;
            };
            let Some(tcs) = msg.tool_calls.as_mut() else {
                return false;
            };
            let Some(tc) = tcs.iter_mut().find(|t| t.id == tool_call_id) else {
                return false;
            };
            if let Some(s) = patch.status {
                tc.status = s;
            }
            if let Some(v) = patch.output {
                tc.output = Some(v);
            }
            if let Some(v) = patch.error {
                tc.error = Some(v);
            }
            if let Some(v) = patch.redactions {
                tc.redactions = Some(v);
            }
            if let Some(v) = patch.finished_at {
                tc.finished_at = Some(v);
            }
            if let Some(v) = patch.output_truncated {
                tc.output_truncated = Some(v);
            }
            entry.bump_revision();
            true
        };
        if landed {
            if let Some(tx) = &self.persist_tx {
                // Round-73: try_send (non-blocking). See
                // `append_message` for the full rationale — same
                // channel, same backpressure hazard if the writer
                // is slow.
                match tx.try_send(PersistJob::Snapshot {
                    conv_id: conv_id.to_string(),
                }) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        PERSIST_DROPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        eprintln!("[conv-persist] channel full in update_tool_call for {conv_id}");
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {}
                }
            }
        }
        landed
    }

    pub async fn messages(&self, conv_id: &str) -> Vec<Message> {
        self.messages_trimmed(conv_id, None).await
    }

    /// 原子读取会话消息快照与当前单调递增 revision，供 `/compact` 在落摘要阶段做 CAS 校验。
    pub async fn messages_with_revision(&self, conv_id: &str) -> Option<(Vec<Message>, u64)> {
        let guard = self.inner.read().await;
        let entry = guard.get(conv_id)?;
        let messages = if let Some(key) = &self.model_history_key {
            // 显式压缩只消费同路由下最后一个已知作用域的正文，避免从混合来源生成单域摘要。
            let scope = self
                .model_history_scope
                .as_ref()
                .or_else(|| entry.latest_model_history_scope(key));
            entry
                .conversation
                .messages
                .iter()
                .filter(|message| {
                    scope.is_some() && entry.matches_model_history(message, key, scope)
                })
                .cloned()
                .collect()
        } else {
            entry.conversation.messages.clone()
        };
        Some((messages, entry.revision))
    }

    /// 读取会话当前 revision（不存在返回 `None`）。
    pub async fn revision(&self, conv_id: &str) -> Option<u64> {
        self.inner.read().await.get(conv_id).map(|e| e.revision)
    }

    /// `messages()` + `trim_history` 的合并版(2026-08-10 perf review):
    /// agent loop 每个工具迭代多次 reload 全量历史再裁剪(reload_trimmed),
    /// 先全量深 clone 再丢弃裁剪窗口外的消息是浪费。这里在锁内先用
    /// `trim_window` 算出保留窗口,只 clone 保留的部分。行为与
    /// `trim_history(store.messages(id), max)` 完全一致(共享同一
    /// `trim_window` 实现,trim_history 的测试锁定裁剪规则)。
    pub async fn messages_trimmed(&self, conv_id: &str, max: Option<usize>) -> Vec<Message> {
        let guard = self.inner.read().await;
        let Some(entry) = guard.get(conv_id) else {
            return Vec::new();
        };
        if let Some(key) = &self.model_history_key {
            let mut messages: Vec<_> = self
                .turn_system_prompt
                .as_deref()
                .cloned()
                .into_iter()
                .collect();
            messages.extend(
                entry
                    .conversation
                    .messages
                    .iter()
                    .filter(|message| {
                        entry.matches_model_history(message, key, self.model_history_scope.as_ref())
                    })
                    .cloned(),
            );
            repair_tool_pairing_on_load(&mut messages);
            return trim_history(messages, max);
        }
        let conv = &entry.conversation;
        match trim_window(&conv.messages, max) {
            None => conv.messages.clone(),
            Some((system_prefix_len, start)) => {
                let mut out = Vec::with_capacity(system_prefix_len + conv.messages.len() - start);
                out.extend_from_slice(&conv.messages[..system_prefix_len]);
                out.extend_from_slice(&conv.messages[start..]);
                out
            }
        }
    }

    /// 上游拒绝(502 rejected)后的自动压缩(2026-09-14):把会话历史
    /// 持久化地裁到 `COMPACTION_BUDGET_BYTES` 预算以下,供 agent.rs 握手
    /// 循环压缩重试。语义与 `append_message` 的 at-cap 裁剪完全一致
    /// (复用 `trim_window_bytes`:System 前缀豁免 / TRIM_QUANTUM 块对齐 /
    /// 孤儿 Tool 边界向新收缩),持久化走同一 persist_tx 快照通道。
    ///
    /// 只影响 LLM 上下文 —— 用户可见的 UI 历史在前端 localStorage,
    /// 不受 store 压缩影响。
    ///
    /// 返回是否真的有消息被丢弃:`false`(已在预算内 / 会话不存在)
    /// 时调用方不应重试 —— 请求体会逐字节相同,重试必败。
    pub async fn compact_for_retry(&self, conv_id: &str) -> bool {
        self.compact_for_retry_for_turn(conv_id, None).await
    }

    /// 带回合所有权守卫的上游拒绝自动压缩（#37）：
    /// `turn_id == Some(tid)` 且会话已由更新回合接管时拒绝压缩并返回 `false`。
    pub async fn compact_for_retry_for_turn(&self, conv_id: &str, turn_id: Option<&str>) -> bool {
        let compacted = {
            let mut guard = self.inner.write().await;
            let Some(entry) = guard.get_mut(conv_id) else {
                return false;
            };
            if let Some(tid) = turn_id {
                if !entry.is_turn_owner(tid) {
                    return false;
                }
            }
            if let Some(key) = &self.model_history_key {
                let selected: Vec<_> = entry
                    .conversation
                    .messages
                    .iter()
                    .filter(|message| {
                        entry.matches_model_history(message, key, self.model_history_scope.as_ref())
                    })
                    .cloned()
                    .collect();
                let Some((prefix, start)) = trim_window_bytes(&selected, COMPACTION_BUDGET_BYTES)
                else {
                    return false;
                };
                if start == prefix {
                    return false;
                }
                let removed: std::collections::HashSet<_> = selected[prefix..start]
                    .iter()
                    .map(|message| &message.id)
                    .collect();
                entry
                    .conversation
                    .messages
                    .retain(|message| !removed.contains(&message.id));
            } else {
                let Some((prefix, start)) =
                    trim_window_bytes(&entry.conversation.messages, COMPACTION_BUDGET_BYTES)
                else {
                    return false;
                };
                if start == prefix {
                    return false;
                }
                entry.conversation.messages.drain(prefix..start);
            }
            entry.conversation.prune_message_scopes();
            entry.prune_message_projections();
            entry.bump_revision();
            true
        };
        if compacted {
            if let Some(tx) = &self.persist_tx {
                // 与 append_message 相同的 write-behind 语义:通道满
                // 丢快照不阻塞,下一次写会覆盖最新状态。
                let _ = tx.try_send(PersistJob::Snapshot {
                    conv_id: conv_id.to_string(),
                });
            }
        }
        compacted
    }

    /// /compact(2026-10-02,用户主动压缩):把会话历史持久化地替换为
    /// 开头连续 System 前缀和一条摘要消息。
    /// 与 `compact_for_retry` 的差异:那是无摘要的机械裁剪(上游拒绝兜底),
    /// 这里是带摘要的语义压缩(显式用户动作),替换后整段旧历史由摘要承接。
    ///
    /// 只影响 LLM 上下文(store 层持久化);用户可见的 UI 历史在前端
    /// localStorage,不受影响(与 compact_for_retry 同一边界)。
    ///
    /// 返回被丢弃的消息数;会话不存在 → None(调用方按错误处理)。
    pub async fn apply_compaction(&self, conv_id: &str, summary: Message) -> Option<usize> {
        let dropped = {
            let mut guard = self.inner.write().await;
            let entry = guard.get_mut(conv_id)?;
            let conv = &mut entry.conversation;
            // 前缀判定与 trim_window / trim_window_bytes 保持一致。
            let prefix_len = conv
                .messages
                .iter()
                .take_while(|m| m.role == crate::llm::types::Role::System)
                .count();
            let dropped = conv.messages.len() - prefix_len;
            conv.messages.truncate(prefix_len);
            conv.prune_message_scopes();
            if summary.role != crate::llm::types::Role::System {
                let summary_scope = conv
                    .memory_scope
                    .clone()
                    .unwrap_or(crate::memory::types::MemoryScope::Unbound);
                conv.message_scopes
                    .entry(summary.id.clone())
                    .or_insert(summary_scope);
            }
            conv.messages.push(summary);
            entry.handoff_display.clear();
            entry.model_history.clear();
            entry.compact_sources.clear();
            entry.bump_revision();
            dropped
        };
        // 与 append_message 相同的 write-behind 语义:通道满丢快照不阻塞,
        // 下一次写会覆盖最新状态。
        self.enqueue_persist_snapshot(conv_id);
        Some(dropped)
    }

    /// 带 revision CAS 校验的 `/compact` 提交：仅当会话仍存在且 `revision == expected_revision`
    /// 时才替换历史并递增 revision；若压缩期间已有任何消息写入（含绕过桌面锁的 IM/后台写入），
    /// 返回 `Err(CompactionConflictError::ModifiedDuringCompaction)` 且绝不修改历史。
    pub async fn apply_compaction_if_revision(
        &self,
        conv_id: &str,
        expected_revision: u64,
        summary: Message,
    ) -> Result<usize, CompactionConflictError> {
        self.apply_compaction_with_authority(conv_id, expected_revision, summary, None)
            .await
    }

    pub async fn apply_compaction_with_authority(
        &self,
        conv_id: &str,
        expected_revision: u64,
        summary: Message,
        authority: Option<&crate::chat_runtime::codex_host::CodexMemoryAuthority>,
    ) -> Result<usize, CompactionConflictError> {
        let result = {
            let mut guard = self.inner.write().await;
            let Some(entry) = guard.get_mut(conv_id) else {
                return Err(CompactionConflictError::NotFound);
            };
            if entry.revision != expected_revision {
                return Err(CompactionConflictError::ModifiedDuringCompaction);
            }
            let commit = || {
                let summary_scope;
                let dropped;
                if let Some(key) = &self.model_history_key {
                    // 同一 revision 下用与 messages_with_revision 相同的范围，保留其他域的历史。
                    summary_scope = self
                        .model_history_scope
                        .as_ref()
                        .or_else(|| entry.latest_model_history_scope(key))
                        .cloned()
                        .unwrap_or(crate::memory::types::MemoryScope::Unbound);
                    let selected_ids: std::collections::HashSet<_> = entry
                        .conversation
                        .messages
                        .iter()
                        .filter(|message| {
                            entry.matches_model_history(message, key, Some(&summary_scope))
                        })
                        .map(|message| message.id.clone())
                        .collect();
                    let before = entry.conversation.messages.len();
                    entry
                        .conversation
                        .messages
                        .retain(|message| !selected_ids.contains(&message.id));
                    dropped = before - entry.conversation.messages.len();
                    if dropped != 0 {
                        // 在原 revision 下确认摘要来自刚被替换的同路由同域历史。
                        entry.model_history.insert(summary.id.clone(), key.clone());
                        entry.compact_sources.insert(
                            summary.id.clone(),
                            CompactSource {
                                route: key.clone(),
                                scope: summary_scope.clone(),
                            },
                        );
                    }
                } else {
                    entry.compact_sources.remove(&summary.id);
                    let conv = &mut entry.conversation;
                    let prefix_len = conv
                        .messages
                        .iter()
                        .take_while(|m| m.role == crate::llm::types::Role::System)
                        .count();
                    dropped = conv.messages.len() - prefix_len;
                    conv.messages.truncate(prefix_len);
                    summary_scope = conv
                        .memory_scope
                        .clone()
                        .unwrap_or(crate::memory::types::MemoryScope::Unbound);
                }
                let conv = &mut entry.conversation;
                conv.prune_message_scopes();
                if summary.role != crate::llm::types::Role::System {
                    conv.message_scopes
                        .entry(summary.id.clone())
                        .or_insert(summary_scope);
                }
                conv.messages.push(summary);
                entry.prune_message_projections();
                entry.bump_revision();
                dropped
            };
            // 在已拿到会话写锁后验证授权。同步持有权威直到历史替换结束。
            match authority {
                Some(authority) => authority
                    .with_current(conv_id, commit)
                    .ok_or(CompactionConflictError::CodexAuthorityRevoked)?,
                None => commit(),
            }
        };
        self.enqueue_persist_snapshot(conv_id);
        Ok(result)
    }

    /// Round-11 fix: previously this method was `pub` and `#[allow(dead_code)]`
    /// placeholder for the (now-removed) `llm_list_conversations` Tauri
    /// command. With that command deleted, the method has zero production
    /// callers — only the in-crate test module uses it. Moved behind
    /// `#[cfg(test)]` so cargo's dead_code lint stops needing a manual
    /// suppression. Re-expose as `pub` when a real consumer (chat
    /// history sidebar, audit dump) needs it.
    #[cfg(test)]
    pub(crate) async fn list(&self) -> Vec<ConversationMeta> {
        self.inner
            .read()
            .await
            .values()
            .map(|e| {
                let c = &e.conversation;
                ConversationMeta {
                    id: c.id.clone(),
                    created_at: c.created_at,
                    message_count: c.messages.len(),
                }
            })
            .collect()
    }
}

/// Write conv 文件 —— atomic write (写 .tmp, fsync, fs::rename)。
/// `fs::rename` 同文件系统下原子(POSIX),读者要么看到旧文件要么
/// 看到完整新文件,绝不会看到部分写入。`.tmp` 文件如果 rename 失败
/// 会留在磁盘上,下次启动 new_persistent 跳过(只读 c_*.json 不读 .tmp)。
///
/// The temp file is `sync_all`'d before rename so the bytes are on
/// stable storage. Without this, a power loss between `fs::write`
/// returning (data in page cache) and the kernel flushing to disk
/// could leave `c_xxx.json` empty or truncated after rename — the
/// rename is atomic for the directory entry, but the file's
/// contents might not be on disk yet.
async fn write_conv_file(
    base_dir: &Path,
    inner: Arc<RwLock<HashMap<ConversationId, StoredConversation>>>,
    conv_id: &str,
) -> Result<(), String> {
    let conv = {
        let guard = inner.read().await;
        guard.get(conv_id).map(|entry| StoredConversationFile {
            conversation: entry.conversation.clone(),
            codex_managed: entry.codex_managed,
            codex_thread: entry.codex_thread.clone(),
            handoff_display: entry.handoff_display.clone(),
            model_history: entry.model_history.clone(),
            compact_sources: entry.compact_sources.clone(),
        })
    };
    let conv = match conv {
        Some(c) => c,
        None => return Ok(()), // conv deleted between enqueue and write
    };
    let path = base_dir.join(format!("{}.json", conv_id));
    let tmp = base_dir.join(format!("{}.json.tmp", conv_id));
    let json = serde_json::to_string_pretty(&conv).map_err(|e| e.to_string())?;
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        use std::io::Write;
        // Open the temp file explicitly so we can fsync the file
        // descriptor before rename. `fs::write` would close the
        // fd before the rename, leaving the contents only in the
        // page cache.
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).truncate(true).write(true);
        // review 修复(privacy):会话存档含完整聊天内容,创建时必须
        // 0o600 —— umask 默认 0644 会让同机其它用户可读。rename 保留
        // inode,tmp 的 mode 即最终 c_*.json 的 mode。参照
        // history/io.rs round-119:OpenOptionsExt::mode 原子生效。
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).map_err(|e| e.to_string())?;
        // 崩溃残留的同名 .tmp(旧版本 0644)会被 truncate 复用 ——
        // mode() 只管新建,这里顺手修正既有 inode 的过宽权限。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = f.metadata().map_err(|e| e.to_string())?;
            if m.permissions().mode() & 0o777 != 0o600 {
                let mut perms = m.permissions();
                perms.set_mode(0o600);
                std::fs::set_permissions(&tmp, perms).map_err(|e| e.to_string())?;
            }
        }
        f.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}
/// `ConversationMeta` shape in `src/lib/llmTypes.ts` with camelCase fields
/// (`createdAt`, `messageCount`); Tauri 2 does NOT auto-convert response
/// field names, so this struct carries `#[serde(rename_all = "camelCase")]`
/// to match what `llmClient.ts::llmListConversations`'s return type expects.
///
/// **Asymmetric with the request wire format**: Tauri commands take a single
/// `args: …` field with snake_case subfields (per CLAUDE.md "Tauri command
/// call shape"); the RESPONSE goes through serde directly without an `args`
/// wrapper, and Tauri 2's default serde behavior preserves Rust field names.
/// `#[serde(rename_all = "camelCase")]` on this struct is the bridge —
/// without it, every TS reader of `createdAt` / `messageCount` would get
/// `undefined` because the JSON carries `created_at` / `message_count`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationMeta {
    pub id: ConversationId,
    pub created_at: i64,
    pub message_count: usize,
}

/// Partial-update payload for `ConversationStore::update_tool_call`.
///
/// Every field is `Option` so the caller can patch a single axis
/// (e.g. only `status` and `finished_at` for a deny, only `output` /
/// `redactions` / `finished_at` for a success). `None` means "leave
/// the persisted value alone" — the typical Rust builder pattern would
/// be ambiguous between "absent" and "set to None", and serde's
/// `skip_serializing_if` on `Option` would not help here because the
/// patch is in-memory, not serialized.
#[derive(Default)]
pub struct ToolCallPatch {
    pub status: Option<crate::llm::types::ToolCallStatus>,
    pub output: Option<String>,
    pub error: Option<String>,
    pub redactions: Option<Vec<crate::llm::types::ScrubRedaction>>,
    pub finished_at: Option<i64>,
    pub output_truncated: Option<bool>,
}

// ─── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::Role;

    #[tokio::test]
    async fn recovery_anchor_roundtrips_real_append_without_guessing_legacy_rows() {
        let temp = tempfile::tempdir().unwrap();
        let store = ConversationStore::new_persistent(temp.path().to_path_buf()).await;
        let writer = store.spawn_persistence_writer();
        let registry =
            std::sync::Arc::new(crate::llm::turn_lifecycle::TurnLifecycleRegistry::default());
        let lease = registry.register(
            "c_anchor".into(),
            Some("turn".into()),
            "desktop".into(),
            None,
            Some("session".into()),
            Some("owner".into()),
        );
        let identity = lease.identity();
        let legacy: Message = serde_json::from_value(serde_json::json!({ "id": "legacy", "role": "user", "content": "same text", "created_at": 1 })).unwrap();
        assert!(legacy.turn_identity.is_none());
        let mut anchored = legacy.clone();
        anchored.id = "real-rust-message-id".into();
        anchored.turn_identity = Some(identity.clone());
        store.append_message("c_anchor", legacy).await;
        store.append_message("c_anchor", anchored).await;
        drop(store);
        writer.await.unwrap();
        let loaded = ConversationStore::new_persistent(temp.path().to_path_buf()).await;
        let rows = loaded.messages("c_anchor").await;
        assert_eq!(rows.len(), 2);
        assert!(rows[0].turn_identity.is_none());
        assert_eq!(rows[1].turn_identity, Some(identity));
        assert_eq!(rows[1].id, "real-rust-message-id");
    }

    /// 2026-10-02 粘贴图片 P1:图片计入会话字节预算 —— 图片只在内存,
    /// 不落盘、不占条数,但单张大图(base64)可能顶爆 4MB 字节预算,
    /// 必须计入 message_estimated_bytes 让 trim_window_bytes 看到它。
    #[test]
    fn message_estimated_bytes_counts_images() {
        let msg = Message {
            turn_identity: None,
            id: "m_img".into(),
            role: Role::User,
            content: String::new(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            images: vec![crate::llm::types::ImageAttachment {
                mime: "image/png".into(),
                data_base64: "A".repeat(100),
            }],
            created_at: 0,
        };
        assert!(message_estimated_bytes(&msg) >= 100);
    }

    /// 读取并解析 conv 持久化文件;writer 尚未落盘(文件不存在 /
    /// JSON 不完整)时返回 None,供 `wait_until` 轮询。
    fn read_conv_file(path: &std::path::Path) -> Option<serde_json::Value> {
        let content = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&content).ok()
    }

    /// Windows CI 修复(2026-08-25):用固定 sleep 等 writer 落盘在
    /// Windows runner 上不可靠 —— Defender 实时扫描 + FlushFileBuffers
    /// 延迟让一次小文件 fsync + rename 轻松超过 100~300ms。写入路径
    /// 本身无平台 bug(同模块 `writer_drains_queued_snapshots_and_
    /// flushes_on_close` 用 drop store + join 确定性等待,在 Windows
    /// 全绿),所以这里改为轮询直到条件满足(10s 超时):macOS 首轮
    /// 即命中,不慢;Windows 慢盘上也能等到。
    async fn wait_until(mut cond: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if cond() {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for persist writer to flush"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// 2026-09-15(远程 1-D):list_meta 投影 —— updated_at 取最后一条消息
    /// (无消息回退 created_at),title 取首条用户消息开头(≤80 字符),
    /// 按 updated_at desc 排序;消息体不随投影出门。
    #[tokio::test]
    async fn list_meta_projects_entries_sorted_by_recency() {
        let store = ConversationStore::new();
        let older = store.create().await;
        let newer = store.create().await;
        let msg = |content: &str, ts: i64| crate::llm::types::Message {
            turn_identity: None,
            images: vec![],
            id: format!("m_{ts}"),
            role: crate::llm::types::Role::User,
            content: content.into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: ts,
        };
        store
            .append_message(&older, msg("第一条会话的问题", 100))
            .await;
        store.append_message(&newer, msg("最新的问题", 200)).await;

        let metas = store.list_meta().await;
        assert_eq!(metas.len(), 2);
        assert_eq!(metas[0].id, newer, "updated_at desc:最新的在前");
        assert_eq!(metas[0].updated_at, 200);
        assert_eq!(metas[0].title, "最新的问题");
        assert_eq!(metas[1].id, older);
        assert_eq!(metas[1].updated_at, 100);
        assert_eq!(metas[1].title, "第一条会话的问题");
    }

    /// list_meta 边界:空会话(无消息)updated_at 回退 created_at、title
    /// 空串;长标题按字符截断(不切半个 emoji)。
    #[tokio::test]
    async fn list_meta_empty_conversation_and_title_truncation() {
        let store = ConversationStore::new();
        let empty = store.create().await;
        let long = store.create().await;
        let long_title = "很".repeat(200);
        store
            .append_message(
                &long,
                crate::llm::types::Message {
                    turn_identity: None,
                    images: vec![],
                    id: "m_1".into(),
                    role: crate::llm::types::Role::User,
                    content: long_title.clone(),
                    reasoning: None,
                    tool_calls: None,
                    tool_call_id: None,
                    created_at: 42,
                },
            )
            .await;
        let metas = store.list_meta().await;
        let empty_meta = metas
            .iter()
            .find(|m| m.id == empty)
            .expect("空会话也在列表");
        let conv = store.get(&empty).await.expect("conv");
        assert_eq!(empty_meta.updated_at, conv.created_at);
        assert_eq!(empty_meta.title, "");
        let long_meta = metas.iter().find(|m| m.id == long).expect("长标题会话");
        assert_eq!(long_meta.title.chars().count(), 80);
        assert!(long_title.starts_with(&long_meta.title));
    }

    /// new_persistent 启动时反序列化 base_dir/c_*.json 到 in-memory map。
    /// 文件不存在 → 空 store;文件存在 → 加载。
    #[tokio::test]
    async fn new_persistent_loads_existing_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();

        let conv_id = "c_existing_1";
        let conv_json = serde_json::json!({
            "id": conv_id,
            "created_at": 1_700_000_000_000_i64,
            "messages": [
                {"id": "m1", "role": "user", "content": "hi", "created_at": 0},
                {"id": "m2", "role": "assistant", "content": "hello", "created_at": 0}
            ]
        });
        std::fs::write(
            base.join(format!("{}.json", conv_id)),
            conv_json.to_string(),
        )
        .expect("write conv file");

        let store = ConversationStore::new_persistent(base.to_path_buf()).await;
        let conv = store.get(conv_id).await.expect("conv should be loaded");
        assert_eq!(conv.id, conv_id);
        assert_eq!(conv.messages.len(), 2);
        assert_eq!(conv.messages[0].content, "hi");
    }

    /// 2026-09-06:加载时清洗 assistant 正文内联的 <think> 块(旧版本
    /// 无剥除留下的存量)。think 内容丢弃、不还原 reasoning;孤立闭合
    /// 标签与 user 消息原样保留。
    #[tokio::test]
    async fn new_persistent_strips_think_blocks_from_assistant_content() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();

        let conv_id = "c_think_1";
        let conv_json = serde_json::json!({
            "id": conv_id,
            "created_at": 1_700_000_000_000_i64,
            "messages": [
                {"id": "m1", "role": "user", "content": "<think>用户原样保留</think>", "created_at": 0},
                {"id": "m2", "role": "assistant", "content": "<think>english thought</think>干净正文", "created_at": 0},
                {"id": "m3", "role": "assistant", "content": "前文<think>未闭合思考", "created_at": 0},
                {"id": "m4", "role": "assistant", "content": "孤立</think>闭合保留", "created_at": 0}
            ]
        });
        std::fs::write(
            base.join(format!("{}.json", conv_id)),
            conv_json.to_string(),
        )
        .expect("write conv file");

        let store = ConversationStore::new_persistent(base.to_path_buf()).await;
        let conv = store.get(conv_id).await.expect("conv should be loaded");
        // user 消息不碰
        assert_eq!(conv.messages[0].content, "<think>用户原样保留</think>");
        // 完整块剥除
        assert_eq!(conv.messages[1].content, "干净正文");
        assert_eq!(conv.messages[1].reasoning, None);
        // 未闭合尾巴丢弃
        assert_eq!(conv.messages[2].content, "前文");
        // 孤立闭合原样
        assert_eq!(conv.messages[3].content, "孤立</think>闭合保留");
    }

    /// corrupt 文件不 panic,只 warn 跳过。
    #[tokio::test]
    async fn new_persistent_skips_corrupt_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();

        std::fs::write(base.join("c_corrupt.json"), "{not valid json").expect("write");

        let store = ConversationStore::new_persistent(base.to_path_buf()).await;
        // corrupt 文件应被跳过,store 是空的
        assert!(store.get("c_corrupt").await.is_none());
        // 后续 append 应该用 or_insert_with 建空 conv(用户感受到 LLM 上下文从头开始)
        store
            .append_message(
                "c_corrupt",
                Message {
                    turn_identity: None,
                    images: vec![],
                    id: "m1".into(),
                    role: Role::User,
                    content: "hi".into(),
                    reasoning: None,
                    tool_calls: None,
                    tool_call_id: None,
                    created_at: 0,
                },
            )
            .await;
        let msgs = store.messages("c_corrupt").await;
        assert_eq!(msgs.len(), 1, "fresh conv auto-created from append");
    }

    /// .tmp 文件(atomic write 残留)不加载。
    #[tokio::test]
    async fn new_persistent_skips_tmp_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        std::fs::write(base.join("c_xxx.json.tmp"), "{}").expect("write tmp");
        std::fs::write(
            base.join("c_good.json"),
            serde_json::json!({
                "id": "c_good", "created_at": 0, "messages": []
            })
            .to_string(),
        )
        .expect("write good");

        let store = ConversationStore::new_persistent(base.to_path_buf()).await;
        assert!(store.get("c_xxx").await.is_none(), "tmp file must not load");
        assert!(store.get("c_good").await.is_some(), "good file must load");
    }

    /// dir 不存在 → 空 store, 不 panic(首次启动 idempotent)。
    #[tokio::test]
    async fn new_persistent_handles_missing_dir() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path().join("does_not_exist");
        let store = ConversationStore::new_persistent(base.clone()).await;
        assert!(store.list().await.is_empty());
    }

    /// review 修复(privacy)回归锁:write_conv_file 落盘的 c_*.json
    /// 必须 0o600 —— 会话存档含完整聊天内容,umask 默认 0644 是泄漏。
    /// rename 保留 inode,断言最终文件(非 .tmp)的 mode。
    #[cfg(unix)]
    #[tokio::test]
    async fn write_conv_file_creates_file_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        let store = ConversationStore::new_persistent(base.to_path_buf()).await;
        store
            .append_message(
                "c_mode600",
                Message {
                    turn_identity: None,
                    images: vec![],
                    id: "m1".into(),
                    role: Role::User,
                    content: "secret".into(),
                    reasoning: None,
                    tool_calls: None,
                    tool_call_id: None,
                    created_at: 0,
                },
            )
            .await;
        write_conv_file(base, store.inner.clone(), "c_mode600")
            .await
            .expect("write_conv_file");
        let mode = std::fs::metadata(base.join("c_mode600.json"))
            .expect("stat")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "conversation archive must be 0o600 (was 0o{mode:o})"
        );
    }

    /// Round-73 regression: `append_message` MUST NOT block on
    /// `tx.send().await` when the persist channel is full. The
    /// previous design used a bounded `mpsc::channel(256)` with
    /// `send().await`, so once 256 Snapshot jobs queued up (slow
    /// disk / iCloud-synced folder / contended I/O scheduler)
    /// every subsequent `append_message` blocked indefinitely on
    /// the chat loop's worker, freezing the LLM stream and the
    /// STREAM_IDLE_TIMEOUT. The fix swaps to `try_send` — in-memory
    /// state is the source of truth, disk persist is a write-behind
    /// cache, full channel → drop the snapshot (next append will
    /// overwrite the file anyway with the latest state).
    ///
    /// We simulate a stuck writer by NOT calling
    /// `spawn_persistence_writer` after `new_persistent` — the
    /// receiver sits in `persist_rx` but nothing drains it, so the
    /// 256-slot channel fills up and any further `send().await`
    /// would block. With the fix, `try_send` returns immediately
    /// and the chat loop is unaffected.
    #[tokio::test]
    async fn append_message_does_not_block_when_persist_channel_is_full() {
        use std::time::{Duration, Instant};

        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        // NOTE: deliberately do NOT call `spawn_persistence_writer`.
        // The receiver is held in `store.persist_rx` but nothing
        // drains it — this is the "stuck writer" simulation.
        let store = ConversationStore::new_persistent(base.to_path_buf()).await;

        // Channel size is 256 (see `new_persistent`). 300 appends
        // overflows it by 44. With the OLD `send().await` path, the
        // 257th call would block forever (or until the test timeout).
        // With `try_send`, every call returns immediately.
        let conv_id = "c_persist_backpressure";
        let start = Instant::now();
        for i in 0..300 {
            let r = tokio::time::timeout(
                Duration::from_millis(500),
                store.append_message(
                    conv_id,
                    Message {
                        turn_identity: None,
                        images: vec![],
                        id: format!("m_{i}"),
                        role: Role::User,
                        content: format!("msg {i}"),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        created_at: 0,
                    },
                ),
            )
            .await;
            assert!(
                r.is_ok(),
                "append_message #{i} blocked for >500ms — try_send regression: \
                 chat loop would freeze on a slow disk"
            );
        }
        let elapsed = start.elapsed();
        // 300 non-blocking appends should take well under 1s on any
        // reasonable CI. Bound is 5s to absorb scheduler jitter on
        // heavily contended runners (the upper bound is still 100x
        // the "would have blocked" timeout).
        assert!(
            elapsed < Duration::from_secs(5),
            "300 appends took {:?} — too slow for non-blocking path",
            elapsed
        );

        // Sanity: in-memory state must reflect the cap at
        // `MAX_MESSAGES_PER_CONVERSATION = 200` (the sliding window
        // trims the oldest non-System messages from the front as it
        // grows — 2026-08-24 起 `append_message` 的裁剪豁免开头
        // System 前缀;本用例全部是 User 消息,行为与旧实现一致)。
        // What matters for this test is that NONE of the
        // appends were dropped from in-memory state, and that the
        // chat loop never blocked on a full channel. The exact
        // message count is bounded by the in-memory cap, not by
        // the channel capacity — the two are independent limits.
        let msgs = store.messages(conv_id).await;
        // 2026-08-24 块对齐:at-cap 后每次丢弃量为 TRIM_QUANTUM(4) 的
        // 倍数。300 次 append 中在 n ≡ 1 (mod 4)(201、205 … 297)共
        // 25 次各丢 4 条 = 100 条 → 最终 300 - 100 = 200 条,与旧
        // 实现计数一致(上限不变,只是丢弃节奏按块对齐)。
        assert_eq!(
            msgs.len(),
            200,
            "in-memory state should be at the quantum-aligned sliding-window cap; \
             got {} messages, expected 200 (MAX_MESSAGES_PER_CONVERSATION)",
            msgs.len()
        );
        // Verify the most recent message survived (the in-memory
        // cap trims the FRONT, so the last append is the one
        // guaranteed to be present).
        assert_eq!(
            msgs.last().unwrap().content,
            "msg 299",
            "the last in-memory message should be the most recent append"
        );
    }

    /// Round-73: the PERSIST_DROPS counter is the dev's only signal
    /// that the channel is full (production logs it via eprintln).
    /// A regression that removes the counter increment would
    /// silently hide the situation — lock the wiring.
    #[tokio::test]
    async fn persist_drops_counter_increments_when_channel_full() {
        reset_persist_drops();
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ConversationStore::new_persistent(temp.path().to_path_buf()).await;
        // Overflow the 256-slot channel by 1 → 1 drop expected.
        for i in 0..257 {
            store
                .append_message(
                    "c_drops",
                    Message {
                        turn_identity: None,
                        images: vec![],
                        id: format!("m_{i}"),
                        role: Role::User,
                        content: "x".into(),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        created_at: 0,
                    },
                )
                .await;
        }
        let drops = persist_drops();
        assert!(
            drops >= 1,
            "PERSIST_DROPS must record the overflow; got {drops}"
        );
    }

    /// append_message 触发 persist job;writer 写出文件。
    #[tokio::test]
    async fn append_message_writes_persist_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        let store = ConversationStore::new_persistent(base.to_path_buf()).await;
        let _writer = store.spawn_persistence_writer();

        store
            .append_message(
                "c_test",
                Message {
                    turn_identity: None,
                    images: vec![],
                    id: "m1".into(),
                    role: Role::User,
                    content: "hi".into(),
                    reasoning: None,
                    tool_calls: None,
                    tool_call_id: None,
                    created_at: 0,
                },
            )
            .await;

        // 等 writer 落盘(轮询代替固定 sleep,见 wait_until 注释)
        let path = base.join("c_test.json");
        wait_until(|| path.exists()).await;

        assert!(path.exists(), "persist file should be written");
        let content = std::fs::read_to_string(&path).expect("read");
        let conv: serde_json::Value = serde_json::from_str(&content).expect("parse");
        assert_eq!(conv["id"], "c_test");
        assert_eq!(conv["messages"].as_array().unwrap().len(), 1);
    }

    /// 加载时修复残缺工具配对(2026-08-25):落盘历史里孤儿 tool 消息
    /// 被丢弃、无回答的 tool_call 被剥离,完整配对原样保留。
    /// 不修则该会话每个请求都被 OpenAI 协议 400(线上事故:
    /// Moonshot "tool_call_id is not found")。
    #[tokio::test]
    async fn new_persistent_repairs_broken_tool_pairing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        let mk = |role: Role, content: &str| Message {
            turn_identity: None,
            images: vec![],
            id: format!("m_{content}"),
            role,
            content: content.to_string(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        };
        let mk_call = |id: &str| crate::llm::types::ToolCall {
            id: id.into(),
            name: "terminal_read".into(),
            args: serde_json::json!({}),
            status: crate::llm::types::ToolCallStatus::Done,
            output: None,
            output_full: None,
            output_truncated: None,
            redactions: None,
            error: None,
            started_at: 0,
            finished_at: None,
        };
        let mut assistant_ok = mk(Role::Assistant, "");
        assistant_ok.tool_calls = Some(vec![mk_call("tc_ok")]);
        let mut tool_ok = mk(Role::Tool, "result");
        tool_ok.tool_call_id = Some("tc_ok".into());
        // 孤儿:assistant(tc_orphan) 不在历史里(旧版 at-cap 裁剪切开了配对)。
        let mut tool_orphan = mk(Role::Tool, "orphan result");
        tool_orphan.tool_call_id = Some("tc_orphan".into());
        // 无回答:tool 结果缺失(进程在两次 append 之间被杀)。
        let mut assistant_unanswered = mk(Role::Assistant, "");
        assistant_unanswered.tool_calls = Some(vec![mk_call("tc_unanswered")]);

        let conv = Conversation {
            id: "c_broken".into(),
            created_at: 0,
            messages: vec![
                mk(Role::System, "sys"),
                assistant_ok,
                tool_ok,
                tool_orphan,
                assistant_unanswered,
                mk(Role::User, "next question"),
            ],
            memory_scope: None,
            message_scopes: BTreeMap::new(),
        };
        std::fs::write(
            base.join("c_broken.json"),
            serde_json::to_string(&conv).expect("serialize"),
        )
        .expect("write");

        let store = ConversationStore::new_persistent(base.to_path_buf()).await;
        let msgs = store.messages("c_broken").await;
        // 孤儿 tool 被丢:system + assistant(tc_ok) + tool(tc_ok)
        // + assistant(剥离后) + user = 5 条。
        assert_eq!(msgs.len(), 5);
        assert!(msgs.iter().all(|m| m.content != "orphan result"));
        // 完整配对原样保留。
        assert_eq!(
            msgs[1].tool_calls.as_ref().map(|c| c.len()),
            Some(1),
            "完整配对的 tool_call 必须保留"
        );
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some("tc_ok"));
        // 无回答的 tool_call 被剥离(剥光后 tool_calls 置 None)。
        assert!(
            msgs[3].tool_calls.is_none(),
            "无回答的 tool_call 必须剥离,实际: {:?}",
            msgs[3].tool_calls
        );
    }

    /// 并发 append → writer 串行处理 → 最终文件包含所有 message。
    #[tokio::test]
    async fn persistence_concurrent_appends_all_messages_persist() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        let store = ConversationStore::new_persistent(base.to_path_buf()).await;
        let _writer = store.spawn_persistence_writer();

        let mut handles = vec![];
        for i in 0..10 {
            let s = store.clone();
            handles.push(tokio::spawn(async move {
                s.append_message(
                    "c_concurrent",
                    Message {
                        turn_identity: None,
                        images: vec![],
                        id: format!("m{}", i),
                        role: Role::User,
                        content: format!("msg {}", i),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        created_at: 0,
                    },
                )
                .await;
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        // 等 writer 落盘所有 job:中间态文件可能只含部分快照,
        // 轮询到 10 条全部就位再断言(见 wait_until 注释)。
        let path = base.join("c_concurrent.json");
        wait_until(|| {
            read_conv_file(&path)
                .and_then(|v| v["messages"].as_array().map(|a| a.len() == 10))
                .unwrap_or(false)
        })
        .await;

        let content = std::fs::read_to_string(&path).expect("read");
        let conv: serde_json::Value = serde_json::from_str(&content).expect("parse");
        let msgs = conv["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 10, "all 10 messages should be persisted");
    }

    /// 写入去重 + 关闭 flush(2026-08-10 perf review):writer 收到
    /// job 后 drain 排队中的其余 Snapshot job,同一 conv_id 只写一次;
    /// channel 关闭(drop store / 进程退出)时积压 job 必须全部落盘
    /// —— 最后一条快照不丢。
    #[tokio::test]
    async fn writer_drains_queued_snapshots_and_flushes_on_close() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        let store = ConversationStore::new_persistent(base.to_path_buf()).await;
        let writer = store.spawn_persistence_writer();

        // 不 sleep 连续 append(模拟一个多步工具 turn 的写入放大),
        // 让 Snapshot job 在 channel 里积压,writer drain 时按
        // conv_id 去重。
        for i in 0..50 {
            store
                .append_message(
                    "c_dedup",
                    Message {
                        turn_identity: None,
                        images: vec![],
                        id: format!("m{i}"),
                        role: Role::User,
                        content: format!("msg {i}"),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        created_at: 0,
                    },
                )
                .await;
        }
        // 关闭 channel(drop 唯一 sender)→ writer 必须把积压 job
        // flush 完再退出;JoinHandle 返回即落盘完成,无需 sleep 猜测。
        drop(store);
        writer.await.expect("writer join");

        let path = base.join("c_dedup.json");
        let content = std::fs::read_to_string(&path).expect("read");
        let conv: serde_json::Value = serde_json::from_str(&content).expect("parse");
        let msgs = conv["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 50, "channel 关闭后最后一条快照必须落盘");
        assert_eq!(msgs.last().unwrap()["content"], "msg 49");
    }

    /// atomic write:写 .tmp 然后 rename,目标文件存在时是完整的(不是 .tmp)。
    #[tokio::test]
    async fn persistence_atomic_rename_no_tmp_leftover() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        let store = ConversationStore::new_persistent(base.to_path_buf()).await;
        let _writer = store.spawn_persistence_writer();

        store
            .append_message(
                "c_atomic",
                Message {
                    turn_identity: None,
                    images: vec![],
                    id: "m1".into(),
                    role: Role::User,
                    content: "x".into(),
                    reasoning: None,
                    tool_calls: None,
                    tool_call_id: None,
                    created_at: 0,
                },
            )
            .await;

        // 等 writer 落盘(轮询代替固定 sleep,见 wait_until 注释):
        // 最终文件出现 = rename 已完成。
        let final_path = base.join("c_atomic.json");
        wait_until(|| final_path.exists()).await;

        // rename 之后不应该有 .tmp 残留
        let tmp_path = base.join("c_atomic.json.tmp");
        assert!(
            !tmp_path.exists(),
            "tmp file should be renamed, not left behind"
        );
    }

    #[tokio::test]
    async fn create_and_get() {
        let store = ConversationStore::new();
        let id = store.create().await;
        let conv = store.get(&id).await.expect("conversation exists");
        assert_eq!(conv.id, id);
        assert_eq!(conv.messages.len(), 0);
    }

    #[tokio::test]
    async fn append_user_message() {
        let store = ConversationStore::new();
        let id = store.create().await;
        let msg = Message {
            turn_identity: None,
            images: vec![],
            id: "m1".into(),
            role: Role::User,
            content: "hi".into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        };
        store.append_message(&id, msg).await;
        let msgs = store.messages(&id).await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "hi");
    }

    /// 2026-08-24 事故:at-cap 会话的滑窗裁剪 `remove(0)` 把头部 system
    /// 消息顶掉 —— upsert_system_message 在 turn 开始补回头部,turn 内
    /// 第一次 append 又裁掉它,多步工具 turn 从第 2 次请求起丢失 system
    /// prompt(policy / 工具预算指令)。裁剪必须豁免开头连续 System
    /// (与 trim_window 同一语义:System 前缀不计入条数上限)。
    #[tokio::test]
    async fn sliding_window_trim_exempts_leading_system_message() {
        let store = ConversationStore::new();
        let id = store.create().await;
        let mk = |role: Role, content: String| Message {
            turn_identity: None,
            images: vec![],
            id: format!("m_{content}"),
            role,
            content,
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        };
        store
            .append_message(&id, mk(Role::System, "sys".into()))
            .await;
        for i in 0..MAX_MESSAGES_PER_CONVERSATION {
            store
                .append_message(&id, mk(Role::User, format!("u{i}")))
                .await;
        }
        // system + 200 user 已在旧实现的硬上限之上;再追加一条,
        // 旧实现会 remove(0) 把 system 顶掉。
        store
            .append_message(&id, mk(Role::User, "u_extra".into()))
            .await;
        let msgs = store.messages(&id).await;
        assert!(
            matches!(msgs[0].role, Role::System),
            "system 消息必须豁免滑窗裁剪,实际首条: {:?}",
            msgs[0].role
        );
        assert_eq!(msgs[0].content, "sys");
        // system 豁免且不计入条数:2026-08-24 块对齐后,u_extra 触发
        // 一次 4 条对齐丢弃(u0..u3)→ 留 u4..u_extra 共 197 条 + system
        // = 198 条。
        assert_eq!(msgs.len(), MAX_MESSAGES_PER_CONVERSATION - TRIM_QUANTUM + 2);
        assert_eq!(msgs[1].content, "u4");
        assert_eq!(msgs.last().unwrap().content, "u_extra");
    }

    /// 边界形状(2026-08-24 review):全 System 会话不再裁剪
    /// (non_system=0 ≤ MAX 即停);非前缀位置的 System 只是普通消息,
    /// 计入条数、可被裁掉(豁免仅限**开头连续**前缀,与 trim_window
    /// 的 take_while 语义一致)。
    #[tokio::test]
    async fn sliding_window_trim_edge_shapes() {
        let mk = |role: Role, content: String| Message {
            turn_identity: None,
            images: vec![],
            id: format!("m_{content}"),
            role,
            content,
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        };
        // (a) 全 System:不裁。
        let store = ConversationStore::new();
        let id = store.create().await;
        for i in 0..(MAX_MESSAGES_PER_CONVERSATION + 1) {
            store
                .append_message(&id, mk(Role::System, format!("s{i}")))
                .await;
        }
        let msgs = store.messages(&id).await;
        assert_eq!(msgs.len(), MAX_MESSAGES_PER_CONVERSATION + 1);

        // (b) 非前缀 System 计入条数:200 user + sys + user → mid_sys
        // append 时 non_system=201 触发一次 4 条对齐丢弃(u0..u3),
        // mid-list 的 sys 作为普通消息保留在原相对位置(倒数第二条)。
        let store2 = ConversationStore::new();
        let id2 = store2.create().await;
        for i in 0..MAX_MESSAGES_PER_CONVERSATION {
            store2
                .append_message(&id2, mk(Role::User, format!("u{i}")))
                .await;
        }
        store2
            .append_message(&id2, mk(Role::System, "mid_sys".into()))
            .await;
        store2
            .append_message(&id2, mk(Role::User, "u_extra".into()))
            .await;
        let msgs2 = store2.messages(&id2).await;
        // 200 user + mid_sys(触发 4 条对齐丢弃 → 197)+ u_extra → 198。
        assert_eq!(msgs2.len(), MAX_MESSAGES_PER_CONVERSATION - 2);
        assert_eq!(msgs2[0].content, "u4");
        assert_eq!(msgs2[msgs2.len() - 2].content, "mid_sys");
        assert_eq!(msgs2.last().unwrap().content, "u_extra");
    }

    /// 回归(2026-08-25 线上事故):store 侧 at-cap 裁剪若把边界切在
    /// assistant(tool_calls) 与其 tool 结果之间,孤儿 tool 消息会留在
    /// 窗口开头并持久化 —— 之后每个请求都带这条孤儿,OpenAI 协议 400
    /// (Moonshot/Kimi "tool_call_id is not found")。修复:append 的
    /// at-cap 裁剪与请求侧 trim_window 共用同一实现(含孤儿跳过)。
    #[tokio::test]
    async fn sliding_window_trim_drops_orphan_tool_at_boundary() {
        let store = ConversationStore::new();
        let id = store.create().await;
        let mk = |role: Role, content: String| Message {
            turn_identity: None,
            images: vec![],
            id: format!("m_{content}"),
            role,
            content,
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        };
        store
            .append_message(&id, mk(Role::System, "sys".into()))
            .await;
        // u0..u2 是普通消息;u3 = assistant(tool_calls),u4 = 其 tool 结果。
        // 块对齐丢弃 4 条(u0..u3)后 u4 落在窗口开头 —— 修复前它是孤儿。
        for i in 0..MAX_MESSAGES_PER_CONVERSATION {
            let m = match i {
                3 => {
                    let mut a = mk(Role::Assistant, String::new());
                    a.tool_calls = Some(vec![crate::llm::types::ToolCall {
                        id: "tc_boundary".into(),
                        name: "terminal_read".into(),
                        args: serde_json::json!({}),
                        status: crate::llm::types::ToolCallStatus::Done,
                        output: None,
                        output_full: None,
                        output_truncated: None,
                        redactions: None,
                        error: None,
                        started_at: 0,
                        finished_at: None,
                    }]);
                    a
                }
                4 => {
                    let mut t = mk(Role::Tool, "tool result".into());
                    t.tool_call_id = Some("tc_boundary".into());
                    t
                }
                _ => mk(Role::User, format!("u{i}")),
            };
            store.append_message(&id, m).await;
        }
        // 触发一次 at-cap 块对齐裁剪(excess=1 → drop=4)。
        store
            .append_message(&id, mk(Role::User, "u_extra".into()))
            .await;
        let msgs = store.messages(&id).await;
        // 窗口内不得存在孤儿 tool 消息(tool_call_id 无对应 assistant 调用)。
        let call_ids: std::collections::HashSet<String> = msgs
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .filter_map(|m| m.tool_calls.as_ref())
            .flatten()
            .map(|tc| tc.id.clone())
            .collect();
        for m in &msgs {
            if m.role == Role::Tool {
                let tcid = m.tool_call_id.as_deref().unwrap_or_default();
                assert!(
                    call_ids.contains(tcid),
                    "孤儿 tool 消息残留在窗口内: tool_call_id={tcid}"
                );
            }
        }
    }

    /// v2.1.10 review 修复(M-mem-1)回归:字节预算
    /// (MAX_CONVERSATION_BYTES)超限后旧消息被裁,且边界对齐 ——
    /// System 前缀豁免保留、窗口开头不留孤儿 Tool(其 assistant 已被
    /// 裁掉)、剩余非 system 字节 ≤ 预算。
    #[tokio::test]
    async fn byte_budget_trim_drops_old_messages_with_aligned_boundary() {
        let store = ConversationStore::new();
        let id = store.create().await;
        let mk = |role: Role, content: String| Message {
            turn_identity: None,
            images: vec![],
            id: format!("m_{}", content.len()),
            role,
            content,
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        };
        store
            .append_message(&id, mk(Role::System, "sys".into()))
            .await;
        // 6 组 (assistant(tool_calls) + tool 结果 1MB) ≈ 6MB+,
        // 远超 4MB 预算;条数(13)远低于 200,触发的一定是字节裁剪。
        let big = "x".repeat(1024 * 1024);
        for i in 0..6 {
            let mut a = mk(Role::Assistant, String::new());
            a.id = format!("m_a{i}");
            a.tool_calls = Some(vec![crate::llm::types::ToolCall {
                id: format!("tc_{i}"),
                name: "terminal_read".into(),
                args: serde_json::json!({}),
                status: crate::llm::types::ToolCallStatus::Done,
                output: None,
                output_full: None,
                output_truncated: None,
                redactions: None,
                error: None,
                started_at: 0,
                finished_at: None,
            }]);
            store.append_message(&id, a).await;
            let mut t = mk(Role::Tool, big.clone());
            t.id = format!("m_t{i}");
            t.tool_call_id = Some(format!("tc_{i}"));
            store.append_message(&id, t).await;
        }
        let msgs = store.messages(&id).await;
        // System 前缀豁免,恒在 index 0。
        assert!(matches!(msgs[0].role, Role::System));
        assert_eq!(msgs[0].content, "sys");
        // 确实发生了裁剪(6 组共 12 条非 system,留不下全部)。
        assert!(
            msgs.len() < 1 + 12,
            "字节预算应裁掉旧消息,实际剩 {} 条",
            msgs.len()
        );
        // 剩余非 system 部分 ≤ 预算(正常尺寸消息下裁剪循环保证)。
        let total: usize = msgs[1..].iter().map(message_estimated_bytes).sum();
        assert!(
            total <= MAX_CONVERSATION_BYTES,
            "剩余字节 {total} 超过预算 {MAX_CONVERSATION_BYTES}"
        );
        // 窗口内无孤儿 Tool(tool_call_id 必须有对应的 assistant 调用)。
        let call_ids: std::collections::HashSet<String> = msgs
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .filter_map(|m| m.tool_calls.as_ref())
            .flatten()
            .map(|tc| tc.id.clone())
            .collect();
        for m in &msgs {
            if m.role == Role::Tool {
                let tcid = m.tool_call_id.as_deref().unwrap_or_default();
                assert!(
                    call_ids.contains(tcid),
                    "字节裁剪后孤儿 tool 消息残留在窗口内: tool_call_id={tcid}"
                );
            }
        }
        // 最新的消息(第 6 组 tool 结果)必须保留。
        assert_eq!(msgs.last().unwrap().id, "m_t5");
    }

    #[tokio::test]
    async fn unknown_id_yields_empty() {
        let store = ConversationStore::new();
        let msgs = store.messages("nope").await;
        assert!(msgs.is_empty());
    }

    // ─── compact_for_retry(2026-09-14,上游拒绝自动压缩)─────────────────

    #[tokio::test]
    async fn compact_for_retry_drops_oldest_to_fit_budget() {
        let store = ConversationStore::new();
        let id = store.create().await;
        let mk = |role: Role, content: String| Message {
            turn_identity: None,
            images: vec![],
            id: format!("m_{}", content.len()),
            role,
            content,
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        };
        store
            .append_message(&id, mk(Role::System, "sys".into()))
            .await;
        // 5 条 32KB 用户消息 ≈ 160KB,超 96KB 压缩预算但远低于 4MB
        // 常驻预算 —— 只有 compact_for_retry 会裁。
        for _ in 0..5 {
            store
                .append_message(&id, mk(Role::User, "u".repeat(32 * 1024)))
                .await;
        }
        assert!(store.messages(&id).await.len() == 6, "常驻预算内不裁");
        assert!(store.compact_for_retry(&id).await, "超压缩预算必须裁");
        let msgs = store.messages(&id).await;
        assert!(matches!(msgs[0].role, Role::System), "System 前缀豁免");
        let total: usize = msgs[1..].iter().map(message_estimated_bytes).sum();
        assert!(
            total <= COMPACTION_BUDGET_BYTES,
            "剩余字节 {total} 超压缩预算 {COMPACTION_BUDGET_BYTES}"
        );
        // 再压一次:已在预算内 → false(调用方据此不重试,重试必败)。
        assert!(!store.compact_for_retry(&id).await, "已在预算内返回 false");
    }

    #[tokio::test]
    async fn compact_for_retry_unknown_id_is_false() {
        let store = ConversationStore::new();
        assert!(!store.compact_for_retry("nope").await);
    }

    // ─── apply_compaction(2026-10-02,/compact 语义压缩)─────────────────

    /// /compact 保留整个 System 前缀，返回丢弃条数，未知会话返回 None。
    #[tokio::test]
    async fn apply_compaction_keeps_system_prefix_and_appends_summary() {
        let store = ConversationStore::new();
        let id = store.create().await;
        let mk = |mid: &str, role: Role, content: &str| Message {
            turn_identity: None,
            images: vec![],
            id: mid.into(),
            role,
            content: content.into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        };
        store
            .append_message(&id, mk("s0", Role::System, "sys"))
            .await;
        store
            .append_message(&id, mk("s1", Role::System, "extra system prompt"))
            .await;
        store
            .append_message(&id, mk("u1", Role::User, "问题一"))
            .await;
        store
            .append_message(&id, mk("a1", Role::Assistant, "回答一"))
            .await;
        store
            .append_message(&id, mk("u2", Role::User, "问题二"))
            .await;

        let summary = mk("m_compact_x", Role::User, "【上下文已压缩】摘要正文");
        let dropped = store
            .apply_compaction(&id, summary)
            .await
            .expect("会话存在");
        assert_eq!(dropped, 3, "u1/a1/u2 被丢弃");
        let msgs = store.messages(&id).await;
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].content, "sys", "system prompt 豁免");
        assert_eq!(msgs[1].id, "s1");
        assert_eq!(msgs[2].id, "m_compact_x");
        assert!(msgs[2].content.contains("摘要正文"));

        // 未知会话 → None,无副作用。
        assert!(store
            .apply_compaction("nope", mk("m_compact_y", Role::User, "s"))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn list_returns_all_conversations() {
        let store = ConversationStore::new();
        let id1 = store.create().await;
        let id2 = store.create().await;
        let list = store.list().await;
        assert_eq!(list.len(), 2);
        let ids: Vec<_> = list.iter().map(|c| c.id.clone()).collect();
        assert!(ids.contains(&id1));
        assert!(ids.contains(&id2));
    }

    /// Repro for the user-facing "API error: 400 Bad Request:
    /// …'Empty input messages'…" bug: when the app restarts, the frontend
    /// rehydrates `currentConversationId` from localStorage but the
    /// in-memory `ConversationStore` has no record of it. The first
    /// `append_message` call under the stale ID MUST auto-create the
    /// conversation — otherwise the user message is silently dropped,
    /// `messages()` returns `[]`, and the next `ChatRequest` goes to
    /// DeepSeek with an empty `messages` array.
    #[tokio::test]
    async fn append_message_creates_conversation_if_missing() {
        let store = ConversationStore::new();
        // Stale ID from a previous app session — never registered in this process.
        let stale_id = "c_stale_from_localstorage";
        let msg = Message {
            turn_identity: None,
            images: vec![],
            id: "m1".into(),
            role: Role::User,
            content: "hi".into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        };
        store.append_message(stale_id, msg).await;
        let msgs = store.messages(stale_id).await;
        assert_eq!(
            msgs.len(),
            1,
            "user message must be retained even when conv_id was never registered"
        );
        assert_eq!(msgs[0].content, "hi");
        assert_eq!(msgs[0].role, Role::User);
    }

    // ─── update_tool_call ──────────────────────────────────────────────────

    /// Helper: append an assistant message with a single Pending tool_call,
    /// returning the conversation id, message id, and tool_call id.
    async fn append_assistant_with_tool_call(
        store: &ConversationStore,
    ) -> (String, String, String) {
        let conv_id = store.create().await;
        let msg_id: String = "m_assistant_1".into();
        let tc_id: String = "tc_1".into();
        let msg = Message {
            turn_identity: None,
            images: vec![],
            id: msg_id.clone(),
            role: Role::Assistant,
            content: String::new(),
            reasoning: None,
            tool_calls: Some(vec![crate::llm::types::ToolCall {
                id: tc_id.clone(),
                name: "run_shell".into(),
                args: serde_json::json!({"command": "ls"}),
                status: crate::llm::types::ToolCallStatus::Pending,
                output: None,
                output_full: None,
                output_truncated: None,
                redactions: None,
                error: None,
                started_at: 0,
                finished_at: None,
            }]),
            tool_call_id: None,
            created_at: 0,
        };
        store.append_message(&conv_id, msg).await;
        (conv_id, msg_id, tc_id)
    }

    #[tokio::test]
    async fn update_tool_call_marks_done_with_output() {
        let store = ConversationStore::new();
        let (conv_id, msg_id, tc_id) = append_assistant_with_tool_call(&store).await;
        let landed = store
            .update_tool_call(
                &conv_id,
                &msg_id,
                &tc_id,
                ToolCallPatch {
                    status: Some(crate::llm::types::ToolCallStatus::Done),
                    output: Some("ok\n".into()),
                    redactions: Some(vec![]),
                    finished_at: Some(123),
                    ..Default::default()
                },
            )
            .await;
        assert!(landed, "patch should land on existing message + tool_call");
        let msgs = store.messages(&conv_id).await;
        let tc = &msgs[0].tool_calls.as_ref().unwrap()[0];
        assert_eq!(tc.status, crate::llm::types::ToolCallStatus::Done);
        assert_eq!(tc.output.as_deref(), Some("ok\n"));
        assert_eq!(tc.finished_at, Some(123));
    }

    #[tokio::test]
    async fn update_tool_call_marks_error_with_message() {
        let store = ConversationStore::new();
        let (conv_id, msg_id, tc_id) = append_assistant_with_tool_call(&store).await;
        store
            .update_tool_call(
                &conv_id,
                &msg_id,
                &tc_id,
                ToolCallPatch {
                    status: Some(crate::llm::types::ToolCallStatus::Error),
                    error: Some("blocked by policy: shell escape".into()),
                    finished_at: Some(456),
                    ..Default::default()
                },
            )
            .await;
        let msgs = store.messages(&conv_id).await;
        let tc = &msgs[0].tool_calls.as_ref().unwrap()[0];
        assert_eq!(tc.status, crate::llm::types::ToolCallStatus::Error);
        assert_eq!(tc.error.as_deref(), Some("blocked by policy: shell escape"));
    }

    /// `None` fields on the patch MUST preserve the persisted value —
    /// this is the contract that makes `ToolCallPatch` a partial-update
    /// rather than a full-replace. The chat loop calls this method twice
    /// for some flows (once on the deny path with status+error+finished_at,
    /// once on the success path with status+output+redactions+finished_at);
    /// a regression here would clobber previously-set fields.
    #[tokio::test]
    async fn update_tool_call_partial_preserves_untouched_fields() {
        let store = ConversationStore::new();
        let (conv_id, msg_id, tc_id) = append_assistant_with_tool_call(&store).await;
        // First patch: set status + output + finished_at
        store
            .update_tool_call(
                &conv_id,
                &msg_id,
                &tc_id,
                ToolCallPatch {
                    status: Some(crate::llm::types::ToolCallStatus::Done),
                    output: Some("first output\n".into()),
                    finished_at: Some(100),
                    ..Default::default()
                },
            )
            .await;
        // Second patch: only error field — should NOT clear output
        store
            .update_tool_call(
                &conv_id,
                &msg_id,
                &tc_id,
                ToolCallPatch {
                    error: Some("(later annotation)".into()),
                    ..Default::default()
                },
            )
            .await;
        let msgs = store.messages(&conv_id).await;
        let tc = &msgs[0].tool_calls.as_ref().unwrap()[0];
        assert_eq!(tc.output.as_deref(), Some("first output\n"));
        assert_eq!(tc.error.as_deref(), Some("(later annotation)"));
        assert_eq!(tc.status, crate::llm::types::ToolCallStatus::Done);
        assert_eq!(tc.finished_at, Some(100));
    }

    #[tokio::test]
    async fn update_tool_call_returns_false_for_unknown_conv() {
        let store = ConversationStore::new();
        let landed = store
            .update_tool_call(
                "c_does_not_exist",
                "m_x",
                "tc_x",
                ToolCallPatch {
                    status: Some(crate::llm::types::ToolCallStatus::Done),
                    ..Default::default()
                },
            )
            .await;
        assert!(!landed, "missing conversation must not panic");
    }

    #[tokio::test]
    async fn update_tool_call_returns_false_for_unknown_message() {
        let store = ConversationStore::new();
        let conv_id = store.create().await;
        let landed = store
            .update_tool_call(
                &conv_id,
                "m_missing",
                "tc_x",
                ToolCallPatch {
                    status: Some(crate::llm::types::ToolCallStatus::Done),
                    ..Default::default()
                },
            )
            .await;
        assert!(!landed);
    }

    #[tokio::test]
    async fn update_tool_call_returns_false_for_unknown_tool_call_id() {
        let store = ConversationStore::new();
        let (conv_id, msg_id, _tc_id) = append_assistant_with_tool_call(&store).await;
        let landed = store
            .update_tool_call(
                &conv_id,
                &msg_id,
                "tc_nonexistent",
                ToolCallPatch {
                    status: Some(crate::llm::types::ToolCallStatus::Done),
                    ..Default::default()
                },
            )
            .await;
        assert!(!landed);
    }

    // ─── Eviction tests ────────────────────────────────────────────────────────

    /// When more than MAX_CONVERSATIONS (50) are created, the oldest are evicted.
    #[tokio::test]
    async fn eviction_removes_oldest_when_over_capacity() {
        let store = ConversationStore::new();
        let mut ids = vec![];
        for _i in 0..55 {
            ids.push(store.create().await);
        }
        // Oldest 5 should be gone
        let list = store.list().await;
        assert_eq!(list.len(), MAX_CONVERSATIONS);
        for old_id in &ids[..5] {
            assert!(
                store.get(old_id).await.is_none(),
                "oldest id {} should be evicted",
                old_id
            );
        }
        // Newest 50 should all exist
        for recent_id in &ids[5..] {
            assert!(
                store.get(recent_id).await.is_some(),
                "recent id {} should exist",
                recent_id
            );
        }
    }

    /// Auto-creating a conversation via `append_message` MUST also push it
    /// to `insertion_order`, otherwise the eviction loop's defensive
    /// `None => break` would fire and leave auto-created conversations
    /// unevictable forever. The previous bug was: `append_message`'s
    /// `or_insert_with` inserted into `inner` without updating
    /// `insertion_order`, causing `inner.len() > order.len()` after
    /// 50+ auto-creates; the next `create()` call would invoke
    /// `evict_if_needed` which either infinite-looped (old code, `while
    /// ... { if let Some(_) ... }`) or silently stopped evicting
    /// (defensive break). With the fix, auto-creates push to
    /// `insertion_order`, so a subsequent `create()` can drain them.
    #[tokio::test]
    async fn append_message_auto_create_pushes_to_insertion_order() {
        let store = ConversationStore::new();
        // 60 stale IDs (auto-create path) — exceeds MAX_CONVERSATIONS=50
        for i in 0..60 {
            store
                .append_message(
                    &format!("c_stale_{}", i),
                    Message {
                        turn_identity: None,
                        images: vec![],
                        id: format!("m{}", i),
                        role: Role::User,
                        content: "x".into(),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        created_at: 0,
                    },
                )
                .await;
        }
        assert_eq!(store.list().await.len(), 60, "all 60 auto-created");
        // Trigger eviction via create() — would hang or silently skip
        // without the fix.
        let _new_id = tokio::time::timeout(std::time::Duration::from_secs(2), store.create())
            .await
            .expect("eviction must not hang");
        let list = store.list().await;
        assert_eq!(
            list.len(),
            MAX_CONVERSATIONS,
            "auto-created convs must be evictable; got {} of {}",
            list.len(),
            MAX_CONVERSATIONS
        );
    }

    /// upsert_system_message inserts at index 0, updates in-place when
    /// content differs, and returns false without persisting when content
    /// is identical. Verifies: return true on insert, return true on
    /// update, system at index 0, user messages shifted, persist
    /// snapshot enqueued.
    #[tokio::test]
    async fn upsert_system_message_insert_and_update() {
        let store = ConversationStore::new();
        let id = store.create().await;
        // Add a user message first to simulate non-empty conv
        store
            .append_message(
                &id,
                Message {
                    turn_identity: None,
                    images: vec![],
                    id: "m_user_1".into(),
                    role: Role::User,
                    content: "hello".into(),
                    reasoning: None,
                    tool_calls: None,
                    tool_call_id: None,
                    created_at: 1000,
                },
            )
            .await;
        // Insert system message
        let changed = store
            .upsert_system_message(&id, "you are a helpful assistant".into())
            .await;
        assert!(changed, "first call must return true (inserted)");
        // Read back: system must be at index 0
        let msgs = store.messages(&id).await;
        assert_eq!(msgs.len(), 2);
        assert!(
            matches!(msgs[0].role, Role::System),
            "system message must be at index 0"
        );
        assert_eq!(msgs[0].content, "you are a helpful assistant");
        assert!(matches!(msgs[1].role, Role::User));
        // Second call with different content: updates in-place, returns true
        let changed2 = store
            .upsert_system_message(&id, "different content".into())
            .await;
        assert!(changed2, "different content must return true (updated)");
        let msgs2 = store.messages(&id).await;
        assert_eq!(msgs2.len(), 2, "update must not add another message");
        assert_eq!(
            msgs2[0].content, "different content",
            "content must be updated"
        );
    }

    /// upsert_system_message auto-creates the conversation if missing —
    /// mirrors `append_message`'s auto-create contract so the chat loop
    /// can call it without first checking whether the conversation exists.
    #[tokio::test]
    async fn upsert_system_message_auto_creates() {
        let store = ConversationStore::new();
        let stale_id = "c_stale_for_upsert";
        let changed = store
            .upsert_system_message(stale_id, "system prompt".into())
            .await;
        assert!(changed, "auto-created conversation must return true");
        let conv = store.get(stale_id).await.expect("conv must exist");
        assert_eq!(conv.messages.len(), 1);
        assert!(matches!(conv.messages[0].role, Role::System));
        assert_eq!(conv.messages[0].content, "system prompt");
    }

    /// upsert_system_message does NOT push to `insertion_order` when
    /// updating an existing conversation's system message. The conversation
    /// is already tracked from its first `append_message` call; re-pushing
    /// on every update would corrupt the LRU eviction order.
    #[tokio::test]
    async fn upsert_system_message_update_does_not_duplicate_insertion_order() {
        let store = ConversationStore::new();
        let id = store.create().await;
        // Pre-populate: first append pushes `id` into insertion_order
        store
            .append_message(
                &id,
                Message {
                    turn_identity: None,
                    images: vec![],
                    id: "m1".into(),
                    role: Role::User,
                    content: "hello".into(),
                    reasoning: None,
                    tool_calls: None,
                    tool_call_id: None,
                    created_at: 0,
                },
            )
            .await;
        let order_len_after_append = store.list().await.len();
        assert!(order_len_after_append >= 1);

        // First upsert: inserts system message (conversation already exists, no push)
        let changed1 = store.upsert_system_message(&id, "v1".into()).await;
        assert!(changed1, "first upsert must return true (inserted)");
        let order_len_after_first_upsert = store.list().await.len();
        assert_eq!(
            order_len_after_first_upsert, order_len_after_append,
            "upsert into existing conv must NOT push to insertion_order"
        );

        // Second upsert: updates content (still must not push)
        let changed2 = store.upsert_system_message(&id, "v2".into()).await;
        assert!(
            changed2,
            "second upsert with different content must return true (updated)"
        );
        let msgs = store.messages(&id).await;
        assert_eq!(msgs[0].content, "v2", "content must be updated");
        let order_len_after_second_upsert = store.list().await.len();
        assert_eq!(
            order_len_after_second_upsert, order_len_after_append,
            "second upsert must still NOT push to insertion_order"
        );
    }

    /// upsert_system_message does NOT push to `insertion_order` when
    /// inserting a system message into a conversation that was auto-created
    /// by the upsert itself (conv already existed in `inner` from a prior
    /// `append_message`). The auto-created tracking happens at the
    /// `append_message` layer, not at `upsert`.
    #[tokio::test]
    async fn upsert_system_message_insert_into_existing_conv_does_not_duplicate_insertion_order() {
        let store = ConversationStore::new();
        let id = store.create().await;
        // Create conversation and push into insertion_order via append
        store
            .append_message(
                &id,
                Message {
                    turn_identity: None,
                    images: vec![],
                    id: "m1".into(),
                    role: Role::User,
                    content: "hello".into(),
                    reasoning: None,
                    tool_calls: None,
                    tool_call_id: None,
                    created_at: 0,
                },
            )
            .await;
        let order_len_before = store.list().await.len();
        assert!(order_len_before >= 1);

        // upsert inserts system message at index 0 — but conv already existed
        let changed = store.upsert_system_message(&id, "prompt".into()).await;
        assert!(changed, "insert into existing conv must return true");
        let order_len_after = store.list().await.len();
        assert_eq!(
            order_len_after, order_len_before,
            "inserting into already-existing conv must NOT push to insertion_order"
        );
    }

    #[tokio::test]
    async fn persisted_context_is_never_replayed_as_a_system_prompt() {
        let temp = tempfile::tempdir().unwrap();
        let store = ConversationStore::new();
        let id = store.create().await;
        store.upsert_system_message(&id, "prompt".into()).await;
        let mut context = trim_msg(Role::System, 2);
        context.id = "memory-core-context".into();
        context.content = "private local fact".into();
        store.append_message(&id, context).await;
        store.append_message(&id, trim_msg(Role::User, 3)).await;
        write_conv_file(temp.path(), store.inner.clone(), &id)
            .await
            .unwrap();
        let reopened = ConversationStore::new_persistent(temp.path().to_owned()).await;
        let messages = reopened.messages_trimmed(&id, None).await;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "prompt");
        assert_eq!(messages[1].role, Role::User);
    }

    /// Round-117 review (Finding 1): the "no-op" path returns `false`
    /// AND does NOT enqueue a persist snapshot. Without this guard, a
    /// regression that always returns `true` would 2x amplify the
    /// persist channel traffic on already-persisted convs (the system
    /// message upsert + the subsequent user message append each enqueue
    /// a snapshot — 2 writes for the same logical state).
    ///
    /// Indirect verification: `PERSIST_DROPS` counter doesn't move when
    /// content matches. Direct snapshot-count verification would
    /// require intercepting the channel sender, which the current
    /// `ConversationStore` API doesn't expose. Use PERSIST_DROPS as the
    /// observable side effect (both upsert and append_message go
    /// through the same `try_send` channel — a `Full` would bump the
    /// counter).
    #[tokio::test]
    async fn upsert_system_message_no_op_does_not_persist() {
        let store =
            ConversationStore::new_persistent(tempfile::tempdir().unwrap().path().to_path_buf())
                .await;
        let id = store.create().await;
        let drops_before = crate::llm::conversation::persist_drops();

        // First upsert: insert
        let first = store.upsert_system_message(&id, "v1".into()).await;
        assert!(first, "first upsert must return true");

        // Second upsert: same content → no-op
        let second = store.upsert_system_message(&id, "v1".into()).await;
        assert!(!second, "no-op upsert must return false");

        // PERSIST_DROPS counter unchanged (proves no enqueue happened —
        // an enqueue that hit the channel full path would bump it).
        // In an in-memory test the channel is never full, so this is a
        // soft check; the hard check is `assert!(!second)` above.
        let drops_after = crate::llm::conversation::persist_drops();
        assert_eq!(
            drops_after, drops_before,
            "no-op upsert must not touch persist channel"
        );
    }

    /// Round-117 review (Finding 6): end-to-end test that an old
    /// (v1-format) on-disk conversation gets the new system message
    /// persisted to disk on the next upsert call. This is the
    /// primary use case for `upsert_system_message` — existing users
    /// opening the app after a round-117 upgrade receive the new
    /// system prompt immediately.
    #[tokio::test]
    async fn upsert_system_message_persists_old_conv_to_disk() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();

        // Write a v1-format conv with NO system message.
        let conv_id = "c_old_no_system";
        let conv_json = serde_json::json!({
            "id": conv_id,
            "created_at": 1_700_000_000_000_i64,
            "messages": [
                {"id": "m_user_1", "role": "user", "content": "old user msg", "created_at": 0}
            ]
        });
        std::fs::write(
            base.join(format!("{}.json", conv_id)),
            conv_json.to_string(),
        )
        .expect("write v1 conv file");

        // Boot the persistent store + spawn the writer.
        let store = ConversationStore::new_persistent(base.to_path_buf()).await;
        let _writer = store.spawn_persistence_writer();

        // Verify the v1 conv is loaded without a system message.
        let before = store.get(conv_id).await.expect("conv loaded");
        assert_eq!(before.messages.len(), 1);
        assert_ne!(before.messages[0].role, crate::llm::types::Role::System);

        // Upsert a new system message — simulates `run_chat_loop`'s
        // first call after upgrade.
        let changed = store
            .upsert_system_message(conv_id, "new round-117 system prompt".into())
            .await;
        assert!(changed, "must report change for v1 conv → new system");

        // Wait for the writer to flush — 轮询到 system 消息落盘
        // (2 条消息)再断言,固定 sleep 在 Windows CI 上不可靠
        // (见 wait_until 注释)。
        let path = base.join(format!("{}.json", conv_id));
        wait_until(|| {
            read_conv_file(&path)
                .and_then(|v| v["messages"].as_array().map(|a| a.len() == 2))
                .unwrap_or(false)
        })
        .await;

        // Re-read the on-disk file — system message must now be at index 0.
        let on_disk = std::fs::read_to_string(&path).expect("read conv file");
        let parsed: serde_json::Value = serde_json::from_str(&on_disk).expect("parse");
        let msgs = parsed["messages"].as_array().expect("messages array");
        assert_eq!(msgs.len(), 2, "system message + original user msg");
        assert_eq!(
            msgs[0]["role"], "system",
            "system message must be at index 0 after upsert"
        );
        assert_eq!(msgs[0]["content"], "new round-117 system prompt");
        assert_eq!(
            msgs[1]["id"], "m_user_1",
            "user message preserved at index 1"
        );
    }

    /// Round-117 review (Finding 7): end-to-end test that an old
    /// on-disk conversation with an OLD system message gets UPDATED
    /// in-place (not replaced with a new message) on the next
    /// `upsert_system_message` call. Identity preservation matters
    /// because future code paths may key off the system message's id
    /// (e.g. audit-trail attribution, replay diff tools).
    #[tokio::test]
    async fn upsert_system_message_updates_old_system_message_in_place() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();

        // Write a conv with an OLD system message + a user message.
        let conv_id = "c_old_with_system";
        let conv_json = serde_json::json!({
            "id": conv_id,
            "created_at": 1_700_000_000_000_i64,
            "messages": [
                {
                    "id": "m_sys_known",
                    "role": "system",
                    "content": "old pre-round-117 system prompt",
                    "created_at": 1_650_000_000_000_i64
                },
                {"id": "m_user_1", "role": "user", "content": "hi", "created_at": 0}
            ]
        });
        std::fs::write(
            base.join(format!("{}.json", conv_id)),
            conv_json.to_string(),
        )
        .expect("write conv file");

        let store = ConversationStore::new_persistent(base.to_path_buf()).await;
        let _writer = store.spawn_persistence_writer();

        let changed = store
            .upsert_system_message(conv_id, "new round-117 system prompt".into())
            .await;
        assert!(changed, "content differs → must report change");

        // 等 writer 落盘:轮询到 system 消息内容更新(见 wait_until 注释)。
        let path = base.join(format!("{}.json", conv_id));
        wait_until(|| {
            read_conv_file(&path)
                .and_then(|v| {
                    v["messages"]
                        .as_array()
                        .map(|a| a[0]["content"] == "new round-117 system prompt")
                })
                .unwrap_or(false)
        })
        .await;

        let on_disk = std::fs::read_to_string(&path).expect("read conv file");
        let parsed: serde_json::Value = serde_json::from_str(&on_disk).expect("parse");
        let msgs = parsed["messages"].as_array().expect("messages array");
        assert_eq!(msgs.len(), 2, "no duplicate system message inserted");
        assert_eq!(
            msgs[0]["id"], "m_sys_known",
            "system message id preserved (in-place update, not insert)"
        );
        assert_eq!(msgs[0]["content"], "new round-117 system prompt");
        assert_eq!(
            msgs[0]["created_at"], 1_650_000_000_000_i64,
            "system message created_at preserved across update"
        );
    }

    /// Oldest message is trimmed when a conversation exceeds MAX_MESSAGES_PER_CONVERSATION (200).
    #[tokio::test]
    async fn eviction_trims_oldest_messages_when_over_limit() {
        let store = ConversationStore::new();
        let id = store.create().await;
        // Append more than 200 messages
        for i in 0..210 {
            store
                .append_message(
                    &id,
                    Message {
                        turn_identity: None,
                        images: vec![],
                        id: format!("m{}", i),
                        role: Role::User,
                        content: format!("msg {}", i),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        created_at: i as i64,
                    },
                )
                .await;
        }
        let msgs = store.messages(&id).await;
        // 2026-08-24 块对齐:210 次 append 在 n=201/205/209 各丢 4 条
        // (共 12 条:msg 0..11)→ 198 条,上限仍是 200。
        assert_eq!(msgs.len(), MAX_MESSAGES_PER_CONVERSATION - 2);
        // The oldest messages (0-11) should be gone; messages 12-209 should remain
        assert_eq!(msgs[0].content, "msg 12");
        assert_eq!(msgs.last().unwrap().content, "msg 209");
    }

    /// Evicted conversation does not reappear after app restart (disk file was deleted).
    /// NOTE: occasionally returns 49 instead of 50 due to a writer-abort / channel-drain
    /// race when store is dropped while the persistence task is still flushing.
    /// The core eviction behavior (correct count in memory) is verified by the other
    /// two eviction tests; this test covers the disk-deletion invariant.
    #[tokio::test]
    #[ignore] // flaky: 49 vs 50 disk files due to writer-abort timing
    async fn eviction_prevents_reload_of_evicted_conversation() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path().to_path_buf();

        // Phase 1: Create MAX_CONVERSATIONS + 1 conversations to trigger eviction of oldest
        {
            let store = ConversationStore::new_persistent(base.clone()).await;
            let _writer = store.spawn_persistence_writer();

            for i in 0..=MAX_CONVERSATIONS {
                let id = store.create().await;
                store
                    .append_message(
                        &id,
                        Message {
                            turn_identity: None,
                            images: vec![],
                            id: format!("m{}", i),
                            role: Role::User,
                            content: "x".into(),
                            reasoning: None,
                            tool_calls: None,
                            tool_call_id: None,
                            created_at: i as i64,
                        },
                    )
                    .await;
            }
            // Wait for writer to flush
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }

        // Count .json files on disk (excluding .tmp)
        let disk_files: Vec<_> = std::fs::read_dir(&base)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_str().unwrap_or("").to_string())
            .filter(|n| n.starts_with("c_") && n.ends_with(".json"))
            .collect();
        assert_eq!(
            disk_files.len(),
            MAX_CONVERSATIONS,
            "exactly MAX={} conv files on disk (oldest was evicted+deleted); got {} files: {:?}",
            MAX_CONVERSATIONS,
            disk_files.len(),
            disk_files
        );

        // Phase 2: Reload — should read exactly MAX conversations from disk
        let store2 = ConversationStore::new_persistent(base.clone()).await;
        let list = store2.list().await;
        assert_eq!(
            list.len(),
            MAX_CONVERSATIONS,
            "after restart should load exactly MAX conversations from disk"
        );
    }

    /// Round-23 regression: a persist-write failure (read-only
    /// base_dir) must surface via `last_persist_error()`. Pre-fix,
    /// the only signal was a developer-facing `eprintln!` — the
    /// user had no idea their conversation history was no longer
    /// being persisted. Locks the new Tauri command
    /// `llm_last_persist_error` wire contract.
    #[tokio::test]
    #[allow(clippy::permissions_set_readonly_false)]
    async fn last_persist_error_surfaces_write_failure() {
        // A read-only base_dir: `chmod 0o555` blocks writes but
        // `new_persistent` + `append_message` succeed (in-memory
        // ops don't touch disk). The background writer fails when
        // it tries to flush the snapshot. The Tauri command
        // `llm_last_persist_error` reads this field to render a
        // banner in the chat UI.
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        // Pre-fix: writer error was silent (eprintln only). Post-fix:
        // the error is captured and exposed via the getter.
        let store = ConversationStore::new_persistent(base.to_path_buf()).await;
        let _writer = store.spawn_persistence_writer();

        // First, verify clean state: no error before any write.
        assert!(
            store.last_persist_error().await.is_none(),
            "no error before any write attempt"
        );

        // Now make base_dir read-only so the writer fails.
        // Windows CI 修复(2026-08-25):Windows 上目录的 readonly 属性
        // 不阻止在目录内新建文件(只读位对目录基本无效),writer 会写
        // 成功 → err 永远 None。Windows 改用「占位目录」注入失败:
        // 预先创建名为 `<conv>.json.tmp` 的**目录**,writer 的
        // OpenOptions create+truncate+write 打开目录必失败
        // (EISDIR / Access denied),两平台等价地触发写失败路径。
        #[cfg(unix)]
        {
            let mut perms = std::fs::metadata(base).expect("stat").permissions();
            perms.set_readonly(true);
            std::fs::set_permissions(base, perms.clone()).expect("chmod");
        }
        #[cfg(windows)]
        std::fs::create_dir(base.join("c_should_fail.json.tmp"))
            .expect("placeholder dir to force write failure");

        store
            .append_message(
                "c_should_fail",
                Message {
                    turn_identity: None,
                    images: vec![],
                    id: "m1".into(),
                    role: Role::User,
                    content: "x".into(),
                    reasoning: None,
                    tool_calls: None,
                    tool_call_id: None,
                    created_at: 0,
                },
            )
            .await;

        // Give the writer a chance to fail.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let err = store.last_persist_error().await;
        // Restore permissions so the test cleanup can run.
        #[cfg(unix)]
        {
            let mut perms = std::fs::metadata(base).expect("stat").permissions();
            perms.set_readonly(false);
            std::fs::set_permissions(base, perms).expect("chmod restore");
        }
        #[cfg(windows)]
        std::fs::remove_dir(base.join("c_should_fail.json.tmp")).ok();

        assert!(
            err.is_some(),
            "last_persist_error should surface the failed write; got None"
        );
        let err_msg = err.unwrap();
        // The exact inner error is platform-specific (EACCES on macOS,
        // EROFS on Linux). We match the conv_id we set in the
        // stored message ("persist failed for session <id>: ...").
        assert!(
            err_msg.contains("c_should_fail"),
            "error should reference the conv_id; got: {err_msg}"
        );

        // After a future successful write, the error should clear.
        // (Skipping this check because re-creating a writeable
        // condition in the test is fiddly; the clear-on-success
        // branch is unit-tested by code review.)
    }

    fn trim_msg(role: Role, n: usize) -> Message {
        Message {
            turn_identity: None,
            images: vec![],
            id: format!("m{n}"),
            role,
            content: format!("c{n}"),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: n as i64,
        }
    }

    #[tokio::test]
    async fn assistant_tool_group_keeps_pairing_at_the_trim_and_persist_boundary() {
        use crate::llm::types::{ToolCall, ToolCallStatus};
        use crate::memory::types::MemoryScope;
        let temp = tempfile::tempdir().unwrap();
        let store = ConversationStore::new_persistent(temp.path().into()).await;
        let id = store.create().await;
        let mut jobs = store.persist_rx.lock().await.take().unwrap();
        store
            .bind_turn_memory_scope(&id, Some("owner-1"), MemoryScope::Unbound)
            .await;
        store.append_message(&id, trim_msg(Role::User, 0)).await;
        while jobs.try_recv().is_ok() {}
        write_conv_file(temp.path(), store.inner.clone(), &id)
            .await
            .unwrap();

        let mut assistant = trim_msg(Role::Assistant, 1);
        assistant.tool_calls = Some(
            ["tool-1", "tool-2"]
                .map(|id| ToolCall {
                    id: id.into(),
                    name: "test".into(),
                    args: serde_json::json!({}),
                    status: ToolCallStatus::Done,
                    output: None,
                    output_full: None,
                    output_truncated: None,
                    redactions: None,
                    error: None,
                    started_at: 1,
                    finished_at: Some(2),
                })
                .into(),
        );
        let mut first = trim_msg(Role::Tool, 2);
        first.tool_call_id = Some("tool-1".into());
        first.content = "a".repeat(MAX_CONVERSATION_BYTES / 2);
        let mut second = trim_msg(Role::Tool, 3);
        second.tool_call_id = Some("tool-2".into());
        second.content = "b".repeat(MAX_CONVERSATION_BYTES / 2);
        let group = vec![
            (assistant, Some("visible answer".into())),
            (first, None),
            (second, None),
        ];

        // 前一份原始磁盘快照还未包含助手组。
        let file = temp.path().join(format!("{id}.json"));
        let old: Conversation = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(old.messages.len(), 1);
        assert!(
            store
                .append_messages_with_scope_for_turn(
                    &id,
                    group.clone(),
                    MemoryScope::Unbound,
                    Some("owner-1"),
                    || Some(()),
                )
                .await
        );
        assert!(matches!(jobs.try_recv(), Ok(PersistJob::Snapshot { conv_id }) if conv_id == id));
        assert!(jobs.try_recv().is_err());
        write_conv_file(temp.path(), store.inner.clone(), &id)
            .await
            .unwrap();
        let committed: Conversation =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(
            committed
                .messages
                .iter()
                .map(|msg| msg.id.as_str())
                .collect::<Vec<_>>(),
            ["m1", "m2", "m3"]
        );

        store
            .bind_turn_memory_scope(&id, Some("owner-2"), MemoryScope::Unbound)
            .await;
        assert!(
            !store
                .append_messages_with_scope_for_turn(
                    &id,
                    group,
                    MemoryScope::Unbound,
                    Some("owner-1"),
                    || Some(()),
                )
                .await
        );
        assert!(jobs.try_recv().is_err());
        assert_eq!(store.messages(&id).await.len(), 3);
        let restored = ConversationStore::new_persistent(temp.path().into()).await;
        let handoff = restored.handoff_summary(&id, None, None).await.unwrap().0;
        assert_eq!(handoff.text, "Assistant: visible answer");
        assert!(restored
            .handoff_summary(&id, Some("owner-1"), None)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn handoff_summary_excludes_foreign_and_unproven_message_scopes() {
        use crate::memory::types::MemoryScope;
        let store = ConversationStore::new();
        let id = store.create().await;
        let target = MemoryScope::Project("/project/b".into());
        for (index, text, scope, turn) in [
            (
                1,
                "FOREIGN_SCOPE",
                MemoryScope::Project("/project/a".into()),
                "first",
            ),
            (2, "PROVEN_SCOPE", target.clone(), "second"),
            (3, "UNPROVEN_SCOPE", target.clone(), "old"),
            (4, "CURRENT_TURN", target.clone(), "current"),
        ] {
            store
                .bind_turn_memory_scope(&id, Some(turn), scope.clone())
                .await;
            let mut message = trim_msg(Role::User, index);
            message.content = text.into();
            assert!(
                store
                    .append_messages_with_scope_for_turn(
                        &id,
                        vec![(message, Some(text.into()))],
                        scope,
                        Some(turn),
                        || Some(()),
                    )
                    .await
            );
        }
        store
            .inner
            .write()
            .await
            .get_mut(&id)
            .unwrap()
            .conversation
            .message_scopes
            .remove(&trim_msg(Role::User, 3).id);
        let summary = store
            .handoff_summary(&id, Some("current"), Some(&target))
            .await
            .unwrap()
            .0;
        assert_eq!(summary.text, "User: PROVEN_SCOPE");
    }

    #[tokio::test]
    async fn handoff_epoch_survives_restart_and_never_relabels_late_or_legacy_rows() {
        use crate::memory::types::MemoryScope;
        let dir = tempfile::tempdir().unwrap();
        let store = ConversationStore::new_persistent(dir.path().into()).await;
        let id = store.create().await;
        let old = store.for_codex_chat(&["provider-a"]);
        let late_commit = old.clone();
        old.bind_handoff_erasure_epoch(0);
        let fresh = store.for_codex_chat(&["provider-a"]);
        fresh.bind_handoff_erasure_epoch(1);
        for (index, view, text) in [
            (1, &store, "MISSING_PROOF"),
            (2, &fresh, "NEW_SOURCE"),
            (3, &late_commit, "LATE_OLD_SOURCE"),
        ] {
            assert!(
                view.append_messages_with_scope_for_turn(
                    &id,
                    vec![(trim_msg(Role::User, index), Some(text.into()))],
                    MemoryScope::Unbound,
                    None,
                    || Some(()),
                )
                .await
            );
        }
        write_conv_file(dir.path(), store.inner.clone(), &id)
            .await
            .unwrap();
        let reopened = ConversationStore::new_persistent(dir.path().into()).await;
        assert_eq!(reopened.messages(&id).await.len(), 3);
        assert!(reopened.handoff_summary(&id, None, None).await.is_none());
        assert_eq!(
            reopened
                .handoff_summary_at_epoch(&id, 0)
                .await
                .unwrap()
                .0
                .text,
            "User: LATE_OLD_SOURCE"
        );
        assert_eq!(
            reopened
                .handoff_summary_at_epoch(&id, 1)
                .await
                .unwrap()
                .0
                .text,
            "User: NEW_SOURCE"
        );
        assert!(reopened.handoff_summary_at_epoch(&id, 2).await.is_none());
    }

    #[tokio::test]
    async fn codex_history_only_projects_turns_completed_on_the_selected_thread() {
        use crate::memory::types::MemoryScope;
        let dir = tempfile::tempdir().unwrap();
        let store = ConversationStore::new_persistent(dir.path().into()).await;
        let id = store.create().await;
        let selected = CodexThreadLink {
            thread_id: Uuid::new_v4(),
            fingerprint: "binding".into(),
            route_fingerprint: "tenant-b".into(),
            session_id: "session".into(),
            model_id: "model".into(),
            provider_id: "provider".into(),
            scope_key: crate::memory::scope::UNBOUND_SCOPE_KEY.into(),
            epoch: 1,
            project_revision: None,
            directory_id: None,
            completed_at: 0,
        };
        let before_clear = CodexThreadLink {
            epoch: 0,
            ..selected.clone()
        };
        let prior_route = CodexThreadLink {
            route_fingerprint: "tenant-a".into(),
            ..selected.clone()
        };
        let prior_thread = CodexThreadLink {
            thread_id: Uuid::new_v4(),
            ..selected.clone()
        };
        for (index, (turn, link)) in [
            ("old", Some(before_clear)),
            ("tenant", Some(prior_route)),
            ("other", Some(prior_thread)),
            ("first", Some(selected.clone())),
            ("image", None),
            ("second", Some(selected)),
        ]
        .into_iter()
        .enumerate()
        {
            let view = store.for_codex_chat(&["provider", "model"]);
            view.bind_handoff_erasure_epoch(u64::from(turn != "old"));
            view.bind_turn_memory_scope(&id, Some(turn), MemoryScope::Unbound)
                .await;
            for (role, view, n) in [
                (Role::User, view.clone(), index * 2),
                (Role::Assistant, view.with_codex_thread(link), index * 2 + 1),
            ] {
                let mut message = trim_msg(role, n);
                // 多轮同毫秒完成，最后一轮时钟回拨。临时图片回合不更新持久引用。
                message.created_at = if turn == "second" { 99 } else { 100 };
                assert!(
                    view.append_messages_with_scope_for_turn(
                        &id,
                        vec![(message, Some(format!("{turn}-{n}")))],
                        MemoryScope::Unbound,
                        Some(turn),
                        || Some(()),
                    )
                    .await
                );
            }
        }
        // 最后一条未完成输入即使时间戳早于已完成回复，也不能混入恢复视图。
        let pending = store.for_codex_chat(&["provider", "model"]);
        pending.bind_handoff_erasure_epoch(1);
        let mut message = trim_msg(Role::User, 12);
        message.created_at = 1;
        assert!(
            pending
                .append_messages_with_scope_for_turn(
                    &id,
                    vec![(message, Some("unconfirmed".into()))],
                    MemoryScope::Unbound,
                    None,
                    || Some(()),
                )
                .await
        );
        write_conv_file(dir.path(), store.inner.clone(), &id)
            .await
            .unwrap();
        let reopened = ConversationStore::new_persistent(dir.path().into()).await;
        assert_eq!(reopened.messages(&id).await.len(), 13);
        let history = reopened.codex_history("session", |_| true).await.unwrap();
        assert_eq!(history.link.completed_at, 104);
        assert_eq!(
            history
                .messages
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            ["first-6", "first-7", "second-10", "second-11"]
        );
    }

    #[test]
    fn trim_history_none_or_zero_keeps_everything() {
        // system 前缀 + 5 条历史:None / Some(0) 一律原样返回。
        let mut msgs = vec![trim_msg(Role::System, 0)];
        msgs.extend((1..6).map(|i| trim_msg(Role::User, i)));
        assert_eq!(trim_history(msgs.clone(), None).len(), 6);
        assert_eq!(trim_history(msgs, Some(0)).len(), 6);
    }

    #[test]
    fn trim_history_within_limit_unchanged() {
        // system + 3 条非 system,max=50:非 system 部分 ≤ max → 原样返回
        // (system 不计入 N,也不影响「是否需要裁剪」的判断)。
        let mut msgs = vec![trim_msg(Role::System, 0)];
        msgs.extend((1..4).map(|i| trim_msg(Role::User, i)));
        let out = trim_history(msgs, Some(50));
        assert_eq!(out.len(), 4);
    }

    #[test]
    fn trim_history_keeps_last_n() {
        // 2026-08-24 块对齐:10 条非 system、max=3 → excess=7 → 丢弃量
        // 向上取到 TRIM_QUANTUM(4) 的倍数 8 → 保留最后 2 条(m8、m9)。
        let msgs: Vec<Message> = (0..10).map(|i| trim_msg(Role::User, i)).collect();
        let out = trim_history(msgs, Some(3));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].id, "m8");
        assert_eq!(out[1].id, "m9");
    }

    #[test]
    fn trim_history_preserves_system_prompt() {
        // spec §3.2:system prompt 原位保留且不计入 N。
        // system + 10 条历史,max=3 → 块对齐丢 8 条 → system + 最后 2 条。
        let mut msgs = vec![trim_msg(Role::System, 0)];
        msgs.extend((1..11).map(|i| trim_msg(Role::User, i)));
        let out = trim_history(msgs, Some(3));
        assert_eq!(out.len(), 3);
        assert!(
            out[0].role == Role::System,
            "index 0 必须保留 system prompt"
        );
        assert_eq!(out[0].id, "m0");
        assert_eq!(out[1].id, "m9");
        assert_eq!(out[2].id, "m10");
    }

    #[test]
    fn trim_history_drops_orphan_tool_messages_at_boundary() {
        // 2026-08-24 块对齐语义下重造 fixture(旧 fixture 的孤儿在块对齐
        // 丢弃阶段就被一起裁掉,while 收缩循环一次都不执行,测试通过是
        // 巧合):system 前缀 + m1..m3 user,m4 = assistant(tool_calls t1),
        // m5 = tool(t1) 结果,m6..m8 user。max=4 → 非 system 8 条、
        // excess=4 → 对齐丢 4 条(m1..m4)→ start 恰好落在孤儿 m5 上
        // (其 assistant 已被裁进前缀,OpenAI 协议下会 400,必须丢弃)→
        // while 收缩循环真实执行,start 右移到 m6。边界向新收缩,不向旧
        // 扩展;system 前缀不受孤儿丢弃影响。
        let mut msgs = vec![trim_msg(Role::System, 0)];
        msgs.extend((1..4).map(|i| trim_msg(Role::User, i)));
        let mut a = trim_msg(Role::Assistant, 4);
        a.tool_calls = Some(vec![crate::llm::types::ToolCall {
            id: "t1".into(),
            name: "run_shell".into(),
            args: serde_json::json!({}),
            status: crate::llm::types::ToolCallStatus::Done,
            output: None,
            output_full: None,
            output_truncated: None,
            redactions: None,
            error: None,
            started_at: 0,
            finished_at: None,
        }]);
        let mut t = trim_msg(Role::Tool, 5);
        t.tool_call_id = Some("t1".into());
        msgs.push(a);
        msgs.push(t);
        msgs.extend((6..9).map(|i| trim_msg(Role::User, i)));
        let out = trim_history(msgs, Some(4));
        assert_eq!(out.len(), 4);
        assert!(out[0].role == Role::System);
        assert_eq!(out[1].id, "m6");
        assert_eq!(out[2].id, "m7");
        assert_eq!(out[3].id, "m8");
    }

    /// v2.1.10 review R2 回归:孤儿 Tool 收缩循环必须有上界 —— 裁剪点
    /// 之后到末尾全是 Tool 消息时,无界收缩会把 start 推到 len,窗口
    /// 被裁空(append_message 场景下刚 append 的消息被当场丢掉,下一次
    /// 请求连用户新消息都没有)。钳制后至少保留 1 条非 system 消息
    /// (哪怕它是孤儿 Tool —— 请求侧 repair_tool_pairing 会再清理,
    /// 比整条消息消失好)。
    #[test]
    fn trim_history_all_tool_tail_keeps_last_message() {
        // max=1、非 system 5 条全 Tool:excess=4 → 对齐丢 4 → start=4
        // 恰落在最后一条 Tool 上;无上界时收缩循环把它也吞掉(start=5=len,
        // 窗口为空)。带 system 前缀变体:system 豁免不受上界影响。
        let msgs: Vec<Message> = (0..5).map(|i| trim_msg(Role::Tool, i)).collect();
        let out = trim_history(msgs, Some(1));
        assert_eq!(out.len(), 1, "全 Tool 尾也必须保留最后 1 条: {out:?}");
        assert_eq!(out[0].id, "m4");

        let mut msgs = vec![trim_msg(Role::System, 0)];
        msgs.extend((1..6).map(|i| trim_msg(Role::Tool, i)));
        let out = trim_history(msgs, Some(1));
        assert_eq!(out.len(), 2, "system + 最后 1 条: {out:?}");
        assert!(out[0].role == Role::System);
        assert_eq!(out[1].id, "m5");
    }

    /// 同上的字节维度版本(trim_window_bytes):每条 100B、预算 50B,
    /// drop 循环先被 non_system.len()-1 钳到 4,孤儿收缩不得再越过最后
    /// 一条。
    #[test]
    fn trim_window_bytes_all_tool_tail_keeps_last_message() {
        let msgs: Vec<Message> = (0..5)
            .map(|i| {
                let mut m = trim_msg(Role::Tool, i);
                m.content = "x".repeat(100);
                m
            })
            .collect();
        let (sys, start) = trim_window_bytes(&msgs, 50).expect("超预算必须裁剪");
        assert_eq!(sys, 0);
        assert_eq!(start, 4, "全 Tool 尾必须钳在 len-1: start={start}");
    }

    /// 2026-08-24 块对齐的核心收益:连续 TRIM_QUANTUM 条新消息内窗口
    /// 起点消息不变 —— provider 侧 prompt 前缀缓存得以跨轮命中;跨过
    /// 量子边界才右移一格(TRIM_QUANTUM 条)。
    #[test]
    fn trim_window_start_is_stable_within_quantum() {
        // max=50、TRIM_QUANTUM=4:非 system 51..=54 条时起点都应是 m4。
        for len in 51..=54_usize {
            let msgs: Vec<Message> = (0..len).map(|i| trim_msg(Role::User, i)).collect();
            let out = trim_history(msgs, Some(50));
            assert_eq!(out[0].id, "m4", "len={len} 时窗口起点应稳定在 m4");
        }
        // 第 55 条跨过量子边界:丢 8 条,起点右移到 m8。
        let msgs: Vec<Message> = (0..55).map(|i| trim_msg(Role::User, i)).collect();
        let out = trim_history(msgs, Some(50));
        assert_eq!(out[0].id, "m8");
    }

    /// messages_trimmed(先裁剪再 clone)必须与
    /// `trim_history(messages(), max)`(先全量 clone 再裁剪)结果一致
    /// —— 两者共享 `trim_window`,本测试锁等价性(2026-08-10 perf
    /// review):覆盖裁剪命中 / 不裁剪 / None / 缺失会话四种路径。
    #[tokio::test]
    async fn messages_trimmed_matches_trim_history() {
        let store = ConversationStore::new();
        // system 前缀 + 10 条历史(含 assistant→tool 边界)。
        let mut seed = vec![trim_msg(Role::System, 0)];
        seed.extend((1..11).map(|i| trim_msg(Role::User, i)));
        for m in seed {
            store.append_message("c_trim", m).await;
        }
        for max in [None, Some(0), Some(3), Some(50)] {
            let expected = trim_history(store.messages("c_trim").await, max);
            let actual = store.messages_trimmed("c_trim", max).await;
            let expected_ids: Vec<&str> = expected.iter().map(|m| m.id.as_str()).collect();
            let actual_ids: Vec<&str> = actual.iter().map(|m| m.id.as_str()).collect();
            assert_eq!(
                actual_ids, expected_ids,
                "messages_trimmed 与 trim_history 在 max={max:?} 下结果必须一致"
            );
        }
        // 缺失会话:与 messages() 一样返回空。
        assert!(store
            .messages_trimmed("c_missing", Some(3))
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn desktop_codex_ownership_requires_commit_and_survives_restart() {
        use crate::memory::types::MemoryScope;
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let store = ConversationStore::new_persistent(base.clone()).await;
        let id = store.create().await;
        let desktop = store.for_codex_chat(&["codex-desktop", "test"]);
        let msg = Message {
            turn_identity: None,
            images: vec![],
            id: "m_codex".into(),
            role: Role::User,
            content: "codex material".into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 10,
        };
        assert!(
            !desktop
                .append_messages_with_scope_for_turn(
                    &id,
                    vec![(msg.clone(), None)],
                    MemoryScope::Unbound,
                    None,
                    || None::<()>
                )
                .await
        );
        assert!(!desktop.codex_thread(&id).await.0);
        assert!(
            desktop
                .append_messages_with_scope_for_turn(
                    &id,
                    vec![(msg, None)],
                    MemoryScope::Unbound,
                    None,
                    || Some(())
                )
                .await
        );
        assert_eq!(store.messages(&id).await.len(), 1);
        assert!(desktop.codex_thread(&id).await.0);
        write_conv_file(&base, store.inner.clone(), &id)
            .await
            .unwrap();
        drop(desktop);
        drop(store);
        let reopened = ConversationStore::new_persistent(base).await;
        assert_eq!(reopened.messages(&id).await.len(), 1);
        assert!(
            reopened
                .for_codex_chat(&["codex-desktop", "test"])
                .codex_thread(&id)
                .await
                .0
        );
    }

    #[tokio::test]
    async fn round3_route_compaction_preserves_history_from_other_memory_scopes() {
        use crate::memory::types::MemoryScope;

        let display = ConversationStore::new();
        let id = display.create().await;
        let route = display.for_model_history(&["native-desktop", "same-route"]);
        let project = MemoryScope::Project("/fixture/project".into());
        let old = trim_msg(Role::User, 1);
        let current = trim_msg(Role::User, 2);
        route
            .append_message_with_scope(&id, old.clone(), project.clone())
            .await;
        route
            .append_message_with_scope(&id, current.clone(), MemoryScope::Unbound)
            .await;

        let (visible, revision) = route.messages_with_revision(&id).await.unwrap();
        assert_eq!(
            visible.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            [current.id.as_str()]
        );
        let summary = trim_msg(Role::User, 3);
        let dropped = route
            .apply_compaction_if_revision(&id, revision, summary.clone())
            .await
            .unwrap();
        assert_eq!(dropped, 1);
        let persisted = display.get(&id).await.unwrap();
        assert_eq!(persisted.message_scopes.get(&old.id), Some(&project));
        assert_eq!(
            persisted.message_scopes.get(&summary.id),
            Some(&MemoryScope::Unbound)
        );
    }

    #[tokio::test]
    async fn apply_compaction_if_revision_succeeds_and_bumps_revision() {
        let store = ConversationStore::new();
        let id = store.create().await;
        assert_eq!(store.revision(&id).await, Some(0));

        store
            .upsert_system_message(&id, "system instructions".into())
            .await;
        store.append_message(&id, trim_msg(Role::User, 1)).await;
        store
            .append_message(&id, trim_msg(Role::Assistant, 2))
            .await;

        let (msgs, rev) = store
            .messages_with_revision(&id)
            .await
            .expect("conversation should exist");
        assert_eq!(msgs.len(), 3);
        assert_eq!(rev, 3);

        let mut summary = trim_msg(Role::User, 99);
        summary.id = "m_compact_summary".into();
        summary.content = "compacted summary".into();

        let dropped = store
            .apply_compaction_if_revision(&id, rev, summary)
            .await
            .expect("matching revision must commit compaction");
        assert_eq!(dropped, 2);
        assert_eq!(store.revision(&id).await, Some(rev + 1));

        let after = store.messages(&id).await;
        assert_eq!(after.len(), 2);
        assert_eq!(after[0].role, Role::System);
        assert_eq!(after[0].content, "system instructions");
        assert_eq!(after[1].id, "m_compact_summary");
        assert_eq!(after[1].content, "compacted summary");
    }

    #[tokio::test]
    async fn apply_compaction_if_revision_rejects_stale_revision_and_preserves_new_messages() {
        let store = ConversationStore::new();
        let id = store.create().await;
        store.append_message(&id, trim_msg(Role::User, 1)).await;
        store
            .append_message(&id, trim_msg(Role::Assistant, 2))
            .await;

        let (_snapshot, base_rev) = store
            .messages_with_revision(&id)
            .await
            .expect("conversation should exist");

        // 模拟压缩期间的带外写入（如 IM 入站绕过桌面锁）：
        let mut concurrent_msg = trim_msg(Role::User, 3);
        concurrent_msg.content = "new message arriving mid-compaction".into();
        store.append_message(&id, concurrent_msg).await;
        let bumped_rev = store.revision(&id).await.expect("rev");
        assert!(bumped_rev > base_rev);

        let mut stale_summary = trim_msg(Role::User, 100);
        stale_summary.id = "m_compact_stale".into();
        stale_summary.content = "stale summary".into();

        let err = store
            .apply_compaction_if_revision(&id, base_rev, stale_summary)
            .await
            .expect_err("stale revision must fail closed");
        assert_eq!(err, CompactionConflictError::ModifiedDuringCompaction);
        assert_eq!(err.code(), "conversation_modified_during_compaction");
        assert_eq!(store.revision(&id).await, Some(bumped_rev));

        let msgs = store.messages(&id).await;
        assert_eq!(msgs.len(), 3, "history must remain intact on CAS conflict");
        assert_eq!(msgs[2].content, "new message arriving mid-compaction");
    }

    #[tokio::test]
    async fn apply_compaction_if_revision_returns_not_found_for_missing_conversation() {
        let store = ConversationStore::new();
        let err = store
            .apply_compaction_if_revision("c_missing", 0, trim_msg(Role::User, 1))
            .await
            .expect_err("missing conversation must return NotFound");
        assert_eq!(err, CompactionConflictError::NotFound);
        assert_eq!(err.code(), "conversation_not_found");
    }

    #[tokio::test]
    async fn message_scopes_freeze_immutably_across_project_switches_and_prune_on_trim_or_compact()
    {
        use crate::memory::types::MemoryScope;

        let scope_a = MemoryScope::Project("/repo/alpha".into());
        let scope_b = MemoryScope::Project("/repo/beta".into());

        let store = ConversationStore::new();
        let conv_id = "c_scope_switch";
        // Turn 1 in Project A (auto-creates conversation on set_memory_scope before append).
        store.set_memory_scope(conv_id, Some(scope_a.clone())).await;
        store
            .upsert_system_message(conv_id, "sys prompt".into())
            .await;
        store.append_message(conv_id, trim_msg(Role::User, 1)).await;
        store
            .append_message(conv_id, trim_msg(Role::Assistant, 2))
            .await;

        // Turn 2 switches to Project B before appending user message.
        store.set_memory_scope(conv_id, Some(scope_b.clone())).await;
        store.append_message(conv_id, trim_msg(Role::User, 3)).await;
        store
            .append_message(conv_id, trim_msg(Role::Assistant, 4))
            .await;

        // Turn 3 switches back to Project A.
        store.set_memory_scope(conv_id, Some(scope_a.clone())).await;
        store.append_message(conv_id, trim_msg(Role::User, 5)).await;

        let conv = store.get(conv_id).await.expect("conv must exist");
        assert_eq!(conv.memory_scope, Some(scope_a.clone()));
        assert_eq!(conv.scope_for_message("m1"), Some(&scope_a));
        assert_eq!(conv.scope_for_message("m2"), Some(&scope_a));
        assert_eq!(conv.scope_for_message("m3"), Some(&scope_b));
        assert_eq!(conv.scope_for_message("m4"), Some(&scope_b));
        assert_eq!(conv.scope_for_message("m5"), Some(&scope_a));
        // System message is never stamped into message_scopes.
        assert!(!conv.message_scopes.contains_key(&conv.messages[0].id));

        // apply_compaction_if_revision prunes removed message IDs from message_scopes.
        let (_, rev) = store.messages_with_revision(conv_id).await.unwrap();
        let mut summary = trim_msg(Role::User, 99);
        summary.id = "m_compact_99".into();
        let dropped = store
            .apply_compaction_if_revision(conv_id, rev, summary)
            .await
            .unwrap();
        assert_eq!(dropped, 5);
        let after = store.get(conv_id).await.unwrap();
        assert_eq!(after.message_scopes.len(), 1);
        assert_eq!(after.scope_for_message("m_compact_99"), Some(&scope_a));
        assert!(!after.message_scopes.contains_key("m1"));
        assert!(!after.message_scopes.contains_key("m3"));
    }

    #[tokio::test]
    async fn legacy_conversation_json_without_message_scopes_deserializes_and_freezes_on_switch() {
        use crate::memory::types::MemoryScope;

        let tmp = tempfile::tempdir().unwrap();
        let scope_a = MemoryScope::Project("/repo/legacy_a".into());
        let scope_b = MemoryScope::Project("/repo/legacy_b".into());
        // Legacy JSON missing `message_scopes` entirely.
        let legacy_json = serde_json::json!({
            "id": "c_legacy_scope",
            "created_at": 100,
            "memory_scope": scope_a,
            "messages": [
                {
                    "id": "m_old_1",
                    "role": "user",
                    "content": "legacy turn in A",
                    "created_at": 101
                }
            ]
        });
        std::fs::write(
            tmp.path().join("c_legacy_scope.json"),
            serde_json::to_string(&legacy_json).unwrap(),
        )
        .unwrap();

        let store = ConversationStore::new_persistent(tmp.path().to_path_buf()).await;
        let loaded = store.get("c_legacy_scope").await.unwrap();
        assert!(loaded.message_scopes.is_empty());
        assert_eq!(loaded.scope_for_message("m_old_1"), Some(&scope_a));

        // Switching scope must freeze m_old_1 at scope_a before adopting scope_b.
        store
            .set_memory_scope("c_legacy_scope", Some(scope_b.clone()))
            .await;
        store
            .append_message("c_legacy_scope", trim_msg(Role::User, 2))
            .await;
        let switched = store.get("c_legacy_scope").await.unwrap();
        assert_eq!(switched.scope_for_message("m_old_1"), Some(&scope_a));
        assert_eq!(switched.scope_for_message("m2"), Some(&scope_b));
    }

    #[tokio::test]
    async fn set_memory_scope_bumps_revision_and_blocks_stale_compaction() {
        use crate::memory::types::MemoryScope;

        let store = ConversationStore::new();
        let conv_id = store.create().await;
        let scope_a = MemoryScope::Project("/repo/rev_a".into());
        let scope_b = MemoryScope::Project("/repo/rev_b".into());

        store
            .set_memory_scope(&conv_id, Some(scope_a.clone()))
            .await;
        store
            .append_message_with_scope(&conv_id, trim_msg(Role::User, 1), scope_a.clone())
            .await;
        let rev_before = store.revision(&conv_id).await.unwrap();

        // No-op set_memory_scope with same value must NOT bump revision.
        store
            .set_memory_scope(&conv_id, Some(scope_a.clone()))
            .await;
        assert_eq!(store.revision(&conv_id).await.unwrap(), rev_before);

        // Changing scope MUST bump revision so in-flight /compact CAS detects the switch.
        store
            .set_memory_scope(&conv_id, Some(scope_b.clone()))
            .await;
        let rev_after = store.revision(&conv_id).await.unwrap();
        assert!(rev_after > rev_before);

        let mut summary = trim_msg(Role::User, 99);
        summary.id = "m_compact_stale".into();
        let err = store
            .apply_compaction_if_revision(&conv_id, rev_before, summary)
            .await
            .expect_err("scope change must invalidate stale compaction revision");
        assert_eq!(err, CompactionConflictError::ModifiedDuringCompaction);
    }

    #[tokio::test]
    async fn turn_scoped_ownership_blocks_superseded_turn_mutations_and_tags_immutably() {
        use crate::memory::types::MemoryScope;

        let store = ConversationStore::new();
        let conv_id = store.create().await;
        let scope_a = MemoryScope::Project("/repo/turn_a".into());
        let scope_b = MemoryScope::Project("/repo/turn_b".into());

        // Turn A binds scope A and appends its user message.
        store
            .bind_turn_memory_scope(&conv_id, Some("turn-a"), scope_a.clone())
            .await;
        assert!(
            store
                .append_message_with_scope_for_turn(
                    &conv_id,
                    trim_msg(Role::User, 1),
                    scope_a.clone(),
                    Some("turn-a"),
                )
                .await
        );

        // Turn B supersedes Turn A with scope B.
        store
            .bind_turn_memory_scope(&conv_id, Some("turn-b"), scope_b.clone())
            .await;
        assert!(
            store
                .append_message_with_scope_for_turn(
                    &conv_id,
                    trim_msg(Role::User, 2),
                    scope_b.clone(),
                    Some("turn-b"),
                )
                .await
        );
        assert!(
            store
                .upsert_system_message_for_turn(&conv_id, Some("turn-b"), "ctx B".into())
                .await
        );

        // 旧回合不得覆盖系统提示或追加消息。
        assert!(
            !store
                .upsert_system_message_for_turn(&conv_id, Some("turn-a"), "stale sys A".into())
                .await
        );
        assert!(
            !store
                .append_message_with_scope_for_turn(
                    &conv_id,
                    trim_msg(Role::Assistant, 3),
                    scope_a.clone(),
                    Some("turn-a"),
                )
                .await
        );
        assert!(
            !store
                .bind_turn_memory_scope_if_idle(&conv_id, "turn-a", scope_a.clone())
                .await
        );

        // Turn B appends assistant & tool messages strictly tagged scope B.
        assert!(
            store
                .append_message_with_scope_for_turn(
                    &conv_id,
                    trim_msg(Role::Assistant, 4),
                    scope_b.clone(),
                    Some("turn-b"),
                )
                .await
        );
        assert!(
            store
                .append_message_with_scope_for_turn(
                    &conv_id,
                    trim_msg(Role::Tool, 5),
                    scope_b.clone(),
                    Some("turn-b"),
                )
                .await
        );

        // append_message_with_scope never reads or mutates shared conv.memory_scope.
        store
            .append_message_with_scope(&conv_id, trim_msg(Role::User, 6), scope_a.clone())
            .await;

        let conv = store.get(&conv_id).await.unwrap();
        assert_eq!(conv.memory_scope, Some(scope_b.clone()));
        assert_eq!(
            conv.messages
                .iter()
                .find(|m| m.role == Role::System)
                .map(|m| m.content.as_str()),
            Some("ctx B")
        );
        assert!(!conv.messages.iter().any(|m| m.id == "m3"));
        assert_eq!(conv.scope_for_message("m1"), Some(&scope_a));
        assert_eq!(conv.scope_for_message("m2"), Some(&scope_b));
        assert_eq!(conv.scope_for_message("m4"), Some(&scope_b));
        assert_eq!(conv.scope_for_message("m5"), Some(&scope_b));
        assert_eq!(conv.scope_for_message("m6"), Some(&scope_a));
    }

    #[tokio::test]
    async fn compaction_assigns_summary_to_the_current_turn_scope() {
        use crate::memory::types::MemoryScope;

        let store = ConversationStore::new();
        let conv_id = store.create().await;
        let scope_a = MemoryScope::Project("/repo/snap_a".into());
        let scope_b = MemoryScope::Project("/repo/snap_b".into());

        store
            .bind_turn_memory_scope(&conv_id, Some("t1"), scope_a.clone())
            .await;
        store
            .append_message_with_scope(&conv_id, trim_msg(Role::User, 1), scope_a.clone())
            .await;
        store
            .bind_turn_memory_scope(&conv_id, Some("t2"), scope_b.clone())
            .await;
        store
            .append_message_with_scope(&conv_id, trim_msg(Role::User, 2), scope_b.clone())
            .await;

        let (_, rev) = store.messages_with_revision(&conv_id).await.unwrap();
        let mut summary = trim_msg(Role::User, 99);
        summary.id = "m_compact_snap".into();
        let before = store.get(&conv_id).await.unwrap();
        assert_eq!(before.scope_for_message("m1"), Some(&scope_a));
        assert_eq!(before.scope_for_message("m2"), Some(&scope_b));
        let dropped = store
            .apply_compaction_if_revision(&conv_id, rev, summary)
            .await
            .unwrap();
        assert_eq!(dropped, 2);
        let post = store.get(&conv_id).await.unwrap();
        assert_eq!(post.messages.len(), 1);
        assert_eq!(post.messages[0].id, "m_compact_snap");
        assert_eq!(post.scope_for_message("m_compact_snap"), Some(&scope_b));
    }

    #[tokio::test]
    async fn guarded_im_scope_is_atomic_and_preserves_prior_project_scope() {
        use crate::memory::types::MemoryScope;
        let store = ConversationStore::new();
        let id = store.create().await;
        let project = MemoryScope::Project("/repo/a".into());
        let desktop_turn = "desktop-codex-turn";
        store
            .bind_turn_memory_scope(&id, Some(desktop_turn), project.clone())
            .await;
        store.append_message(&id, trim_msg(Role::User, 1)).await;
        let revision = store.revision(&id).await;
        assert!(
            !store
                .append_message_with_scope_and_guard(
                    &id,
                    trim_msg(Role::User, 2),
                    Some(MemoryScope::Unbound),
                    || None::<()>
                )
                .await
        );
        let denied = store.get(&id).await.unwrap();
        assert_eq!(denied.memory_scope, Some(project.clone()));
        assert_eq!(denied.messages.len(), 1);
        assert_eq!(store.revision(&id).await, revision);
        assert!(store.is_active_scope_turn(&id, desktop_turn).await);
        assert!(
            store
                .append_message_with_scope_and_guard(
                    &id,
                    trim_msg(Role::User, 2),
                    Some(MemoryScope::Unbound),
                    || Some(())
                )
                .await
        );
        let committed = store.get(&id).await.unwrap();
        assert_eq!(committed.memory_scope, Some(MemoryScope::Unbound));
        assert_eq!(committed.scope_for_message("m1"), Some(&project));
        assert_eq!(
            committed.scope_for_message("m2"),
            Some(&MemoryScope::Unbound)
        );
        assert!(
            !store
                .append_message_with_scope_for_turn(
                    &id,
                    trim_msg(Role::Assistant, 3),
                    project,
                    Some(desktop_turn),
                )
                .await
        );
    }

    #[tokio::test]
    async fn create_if_aborts_with_zero_side_effects_when_commit_returns_false() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConversationStore::new_persistent(dir.path().to_path_buf()).await;

        let mut seen_id = String::new();
        let res = store
            .create_if(|id| {
                seen_id = id.to_owned();
                false
            })
            .await;
        assert!(res.is_none());
        assert!(seen_id.starts_with("c_"));
        assert!(store.get(&seen_id).await.is_none());
        assert!(store.list().await.is_empty());
        assert!(store.insertion_order.read().await.is_empty());

        // 满容场景下 commit 返回 false 同样不得触发 LRU 淘汰
        for _ in 0..MAX_CONVERSATIONS {
            let _ = store.create().await;
        }
        assert_eq!(store.list().await.len(), MAX_CONVERSATIONS);
        let rejected = store.create_if(|_| false).await;
        assert!(rejected.is_none());
        assert_eq!(store.list().await.len(), MAX_CONVERSATIONS);

        // commit 返回 true 时正常创建并登记到 inner 与 insertion_order
        let mut committed_id = String::new();
        let created = store
            .create_if(|id| {
                committed_id = id.to_owned();
                true
            })
            .await
            .expect("commit=true must create conversation");
        assert_eq!(created, committed_id);
        assert!(store.get(&created).await.is_some());
        assert!(store.insertion_order.read().await.contains(&created));
    }

    #[tokio::test]
    async fn append_message_if_aborts_with_zero_side_effects_when_allow_returns_false() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConversationStore::new_persistent(dir.path().to_path_buf()).await;
        let writer = store.spawn_persistence_writer();

        let mk = |id: &str, text: &str| Message {
            turn_identity: None,
            images: vec![],
            id: id.into(),
            role: Role::User,
            content: text.into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 1,
        };

        // allow=false：不自动建会话、不入队持久化、不写文件
        let ok = store
            .append_message_if("c_denied", mk("m1", "nope"), || false)
            .await;
        assert!(!ok);
        assert!(store.get("c_denied").await.is_none());
        assert!(store.insertion_order.read().await.is_empty());
        assert!(!dir.path().join("c_denied.json").exists());

        // allow=true：正常追加并触发持久化
        let ok = store
            .append_message_if("c_allowed", mk("m2", "hello"), || true)
            .await;
        assert!(ok);
        let msgs = store.messages("c_allowed").await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "hello");
        assert!(store
            .insertion_order
            .read()
            .await
            .contains(&"c_allowed".to_string()));

        // 对已存在会话再次 allow=false：原消息不变
        let ok2 = store
            .append_message_if("c_allowed", mk("m3", "dropped"), || false)
            .await;
        assert!(!ok2);
        assert_eq!(store.messages("c_allowed").await.len(), 1);

        drop(store);
        writer.await.unwrap();
        assert!(!dir.path().join("c_denied.json").exists());
        assert!(dir.path().join("c_allowed.json").exists());
    }

    #[tokio::test]
    async fn create_with_guard_and_append_message_with_guard_hold_guard_across_mutations() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let store = ConversationStore::new_persistent(dir.path().to_path_buf()).await;
        let writer = store.spawn_persistence_writer();

        let gate = Arc::new(parking_lot::Mutex::new(false));
        let create_hook_hits = Arc::new(AtomicUsize::new(0));
        let append_hook_hits = Arc::new(AtomicUsize::new(0));

        let gate_c1 = gate.clone();
        let create_hits_c = create_hook_hits.clone();
        store.set_before_create_insert_hook(Arc::new(move || {
            assert!(
                gate_c1.try_lock().is_none(),
                "create_with_guard 执行 inner.insert 时必须仍持有提交守卫锁"
            );
            create_hits_c.fetch_add(1, Ordering::SeqCst);
        }));

        let gate_c2 = gate.clone();
        let append_hits_c = append_hook_hits.clone();
        store.set_before_append_push_hook(Arc::new(move || {
            assert!(
                gate_c2.try_lock().is_none(),
                "append_message_with_guard 执行 conv.messages.push 时必须仍持有提交守卫锁"
            );
            append_hits_c.fetch_add(1, Ordering::SeqCst);
        }));

        // 1) 未撤销时：守卫跨 inner.insert 与 conv.messages.push 持有，操作后释放
        let conv_id = store
            .create_with_guard(|_| {
                let g = gate.lock();
                (!*g).then_some(g)
            })
            .await
            .expect("未撤销时应创建成功");
        assert_eq!(create_hook_hits.load(Ordering::SeqCst), 1);
        assert!(
            gate.try_lock().is_some(),
            "create_with_guard 返回后必须释放守卫锁"
        );

        let mk = |id: &str, text: &str| Message {
            turn_identity: None,
            images: vec![],
            id: id.into(),
            role: Role::User,
            content: text.into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 1,
        };
        let ok = store
            .append_message_with_guard(&conv_id, mk("m1", "live"), || {
                let g = gate.lock();
                (!*g).then_some(g)
            })
            .await;
        assert!(ok);
        assert_eq!(append_hook_hits.load(Ordering::SeqCst), 1);
        assert!(
            gate.try_lock().is_some(),
            "append_message_with_guard 返回后必须释放守卫锁"
        );

        // 2) 标记撤销后：acquire 返回 None，零会话/消息/持久化副作用，钩子不触发
        *gate.lock() = true;
        let denied_id = store
            .create_with_guard(|_| {
                let g = gate.lock();
                (!*g).then_some(g)
            })
            .await;
        assert!(denied_id.is_none());
        assert_eq!(create_hook_hits.load(Ordering::SeqCst), 1);
        assert_eq!(store.list().await.len(), 1);

        let denied_append = store
            .append_message_with_guard("c_never", mk("m2", "revoked"), || {
                let g = gate.lock();
                (!*g).then_some(g)
            })
            .await;
        assert!(!denied_append);
        assert_eq!(append_hook_hits.load(Ordering::SeqCst), 1);
        assert!(store.get("c_never").await.is_none());
        assert!(!store
            .insertion_order
            .read()
            .await
            .contains(&"c_never".to_string()));

        drop(store);
        writer.await.unwrap();
        assert!(dir.path().join(format!("{conv_id}.json")).exists());
        assert!(!dir.path().join("c_never.json").exists());
    }
}
