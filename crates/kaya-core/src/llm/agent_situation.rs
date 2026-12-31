//! crates/kaya-core/src/llm/agent_situation.rs
//! 运行中 agent 态势块渲染 + 注入指纹去重 + recent_activity 回填
//! (2026-09-23,v2.4.0;设计 §4.2)
//!
//! 态势块内容全部来自已过 scrub 的注册表,信任等级与绑定前缀一致。

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::agents::state_registry::{
    snapshot, AgentInstanceState, AgentRunState, AgentStateRegistry,
};
use crate::llm::agent_binding::RecentActivity;
use crate::llm::locale::Locale;
use crate::llm::tools::task_queue::{QueueItem, QueueItemState};
use crate::pty::agy_status::AgyTurnStatus;

/// 态势块单行所需的全部字段(调用方组装:注册表 + 待办计数)。
pub struct SituationEntry {
    pub tab_id: String,
    pub agent_id: String,
    pub state: AgentRunState,
    pub excerpt: String,
    pub permission: Option<String>,
    pub context_pct: Option<u32>,
    pub minutes_ago: u64,
    /// 该 agent 的待办(pending)条数;无数据源时 0。
    pub todo_pending: u32,
    /// 定位:home 折叠后的 cwd(渲染前由 inject_situation 折叠)。
    /// (2026-09-24,分层上下文 v2,spec §3.4)
    pub cwd: Option<String>,
    /// pane 项目标签(注册表 project 字段)。
    pub project: Option<String>,
    /// 当前任务标题(queue 快照中该 agent running 条目)。
    pub current_task: Option<String>,
    /// waiting 时的选项个数(全文走 agent_state 工具)。
    pub options_count: u32,
    pub generation: Option<String>,
    pub model: Option<String>,
    pub native_summary: Option<String>,
    pub agy_status: Option<AgyTurnStatus>,
    pub read_only: bool,
}

fn state_label_zh(state: AgentRunState, agy_status: Option<AgyTurnStatus>) -> &'static str {
    if let Some(status) = agy_status {
        return match status {
            AgyTurnStatus::Idle => "空闲",
            AgyTurnStatus::Working => "工作中",
            AgyTurnStatus::Waiting => "等待确认",
            AgyTurnStatus::Done => "已完成",
            AgyTurnStatus::Error => "出错",
        };
    }
    match state {
        AgentRunState::Busy => "忙",
        AgentRunState::Idle => "空闲",
        AgentRunState::Waiting => "等待确认",
        AgentRunState::Running => "运行中",
        AgentRunState::Exited => "已退出",
    }
}

fn state_label_en(state: AgentRunState, agy_status: Option<AgyTurnStatus>) -> &'static str {
    if let Some(status) = agy_status {
        return match status {
            AgyTurnStatus::Idle => "idle",
            AgyTurnStatus::Working => "working",
            AgyTurnStatus::Waiting => "waiting for confirmation",
            AgyTurnStatus::Done => "done",
            AgyTurnStatus::Error => "error",
        };
    }
    match state {
        AgentRunState::Busy => "busy",
        AgentRunState::Idle => "idle",
        AgentRunState::Waiting => "waiting for confirmation",
        AgentRunState::Running => "running",
        AgentRunState::Exited => "exited",
    }
}

/// 态势块首行(机器注入标记)。
///
/// `reply_language` 用它识别并剥离壳层注入的态势块 —— 标记与渲染同源,
/// 不在别处另抄一份。注入块的正文各字段都是单行(摘要是「 / 」拼接的
/// 屏幕尾部),所以整块不含空行,「到下一个空行为止」是可靠边界。
pub const SITUATION_HEADER_ZH: &str = "[host] 运行中 agent 态势:";
pub const SITUATION_HEADER_EN: &str = "[host] Live agent roster:";
pub const LOCAL_AGY_SITUATION_HEADER_ZH: &str = "[host] 本机只读 AGY 态势:";
pub const LOCAL_AGY_SITUATION_HEADER_EN: &str = "[host] Local read-only AGY status:";

/// 自由文本压成单行(2026-11-11,#172 终审):控制字符(含 CR/LF/TAB)→
/// 空格,连续空白折叠为一个空格,首尾空白裁掉;压平后为空 → None
/// (调用方整段跳过,不渲染空标签 / 空定位段)。
///
/// 态势块「整块不含空行」是 `reply_language` 用「到下一个空行为止」切
/// 机器前缀的边界前提;队列任务标题 / 屏幕摘要 / 路径 / 权限名都可能带
/// CR/LF,会把注入块撕开,残留机器文本参与回答语言判定。
/// 渲染与注入指纹共用本 helper(同源):指纹里不得出现裸换行或分隔符。
fn single_line_opt(text: Option<&str>) -> Option<String> {
    let text = text?;
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_control() || ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        out.push(ch);
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// 渲染 `[host]` 态势块;entries 为空 → None(不注入)。
/// 空 excerpt / None permission / None context / 0 待办 的段一律跳过。
/// 自由文本字段(摘要 / 定位 / 权限 / 当前任务 / 模型 / 原生摘要)一律压成单行,
/// 压平后为空的整段跳过(见 `single_line_opt`)。
pub fn render_situation(entries: &[SituationEntry], locale: Locale) -> Option<String> {
    render_untagged(entries, locale, SITUATION_HEADER_ZH, SITUATION_HEADER_EN)
}

fn render_local_agy_situation(entries: &[SituationEntry], locale: Locale) -> Option<String> {
    render_untagged(
        entries,
        locale,
        LOCAL_AGY_SITUATION_HEADER_ZH,
        LOCAL_AGY_SITUATION_HEADER_EN,
    )
}

fn render_untagged(
    entries: &[SituationEntry],
    locale: Locale,
    header_zh: &str,
    header_en: &str,
) -> Option<String> {
    render_entries_with_header(
        &entries
            .iter()
            .map(|entry| TaggedSituationEntry {
                entry,
                device_tag: None,
                access_tag: None,
            })
            .collect::<Vec<_>>(),
        locale,
        header_zh,
        header_en,
    )
}

struct TaggedSituationEntry<'a> {
    entry: &'a SituationEntry,
    device_tag: Option<String>,
    access_tag: Option<&'static str>,
}

fn render_entries_with_tags(
    entries: &[TaggedSituationEntry<'_>],
    locale: Locale,
) -> Option<String> {
    render_entries_with_header(entries, locale, SITUATION_HEADER_ZH, SITUATION_HEADER_EN)
}

fn render_entries_with_header(
    entries: &[TaggedSituationEntry<'_>],
    locale: Locale,
    header_zh: &str,
    header_en: &str,
) -> Option<String> {
    if entries.is_empty() {
        return None;
    }
    let zh = locale.is_zh();
    let mut out = String::from(if zh { header_zh } else { header_en });
    for item in entries {
        let e = item.entry;
        // 自由文本先压成单行(2026-11-11,#172 终审):空 → 整段跳过。
        let agent_id = single_line_opt(Some(e.agent_id.as_str())).unwrap_or_default();
        let tab_id = single_line_opt(Some(e.tab_id.as_str())).unwrap_or_default();
        let project = single_line_opt(e.project.as_deref());
        let cwd = single_line_opt(e.cwd.as_deref());
        let excerpt = single_line_opt(Some(e.excerpt.as_str()));
        let permission = single_line_opt(e.permission.as_deref());
        let model = single_line_opt(e.model.as_deref());
        let native_summary = single_line_opt(e.native_summary.as_deref());
        let current_task = single_line_opt(e.current_task.as_deref());
        let device_tag = single_line_opt(item.device_tag.as_deref());
        out.push('\n');
        out.push_str("- ");
        if let Some(tag) = device_tag.as_deref() {
            out.push('[');
            out.push_str(tag);
            out.push_str("] ");
        }
        out.push_str(&agent_id);
        out.push_str(if zh { "(tab " } else { " (tab " });
        out.push_str(&tab_id);
        out.push_str(if zh { ")— " } else { ") — " });
        out.push_str(if zh {
            state_label_zh(e.state, e.agy_status)
        } else {
            state_label_en(e.state, e.agy_status)
        });
        // 定位段(2026-09-24,分层上下文 v2,spec §3.4):[project · cwd],空段跳过。
        let location = match (project.as_deref(), cwd.as_deref()) {
            (Some(p), Some(c)) => Some(format!("{p} · {c}")),
            (Some(p), None) => Some(p.to_string()),
            (None, Some(c)) => Some(c.to_string()),
            (None, None) => None,
        };
        if let Some(loc) = location {
            out.push_str(" [");
            out.push_str(&loc);
            out.push(']');
        }
        if let Some(access) = item.access_tag {
            out.push_str(", ");
            out.push_str(access);
        } else if e.read_only {
            out.push_str(if zh { ", 只读" } else { ", read-only" });
        }
        if let Some(ex) = excerpt.as_deref() {
            out.push_str(if zh { ":" } else { ": " });
            out.push_str(ex);
        }
        out.push_str(
            &(if zh {
                format!("({} 分钟前)", e.minutes_ago)
            } else {
                format!(" ({}m ago)", e.minutes_ago)
            }),
        );
        if let Some(p) = permission.as_deref() {
            out.push_str(if zh { ",权限 " } else { ", permission " });
            out.push_str(p);
        }
        if let Some(model) = model.as_deref() {
            out.push_str(if zh { ",模型 " } else { ", model " });
            out.push_str(model);
        }
        if let Some(summary) = native_summary.as_deref() {
            out.push_str(if zh {
                ",原生观察（不是完成证明） "
            } else {
                ", native observation (not completion proof) "
            });
            out.push_str(summary);
        }
        if let Some(c) = e.context_pct {
            out.push_str(
                &(if zh {
                    format!(",上下文 {}%", c)
                } else {
                    format!(", context {}%", c)
                }),
            );
        }
        // 当前任务与 waiting 选项数段(2026-09-24,分层上下文 v2,spec §3.4)。
        if let Some(t) = current_task.as_deref() {
            out.push_str(if zh { ",任务:" } else { ", task: " });
            out.push_str(t);
        }
        if e.options_count > 0 {
            out.push_str(
                &(if zh {
                    format!(",{} 个选项", e.options_count)
                } else {
                    format!(", {} options", e.options_count)
                }),
            );
        }
        if e.todo_pending > 0 {
            out.push_str(
                &(if zh {
                    format!(",待办 {} 条", e.todo_pending)
                } else {
                    format!(", {} pending todo", e.todo_pending)
                }),
            );
        }
    }
    Some(out)
}

/// 注入指纹的稳定输入(v2.4.0 终审 minor-1,2026-09-23):逐条的
/// tab/agent/state/permission/context_pct(10% 档)/todo_pending 以控制
/// 字符分隔拼接;minutes_ago 与 excerpt 刻意不参与 —— 前者随分钟滴答
/// 变化,后者是屏幕尾部原文(spinner / 滚动微变),参与则指纹高频击穿、
/// 去重名存实亡(2026-09-29 静默协议 P0,spec §1.3)。渲染块照常带实时
/// 分钟数与 excerpt(刷新由 should_inject 的 SITUATION_REINJECT_AFTER
/// 时间窗负责)。
fn situation_fingerprint_input(entries: &[SituationEntry]) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    for e in entries {
        let _ = write!(
            s,
            "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1e}",
            e.tab_id,
            e.agent_id,
            e.state.as_str(),
            // 2026-11-11,#172 终审:权限名也是自由文本 —— 与渲染同源压平。
            single_line_opt(e.permission.as_deref()).unwrap_or_default(),
            // context_pct 量化到 10% 档再进指纹(2026-09-29,静默协议 P0
            // spec §1.3):同档抖动(81%→89%)不值得一条注入回合,跨档才
            // 重注。excerpt 同日移出指纹输入(屏幕尾部原文,spinner /
            // 滚动微变每次都击穿去重);渲染块照常带实时 excerpt 与分钟数。
            e.context_pct
                .map(|c| (c / 10).to_string())
                .unwrap_or_default(),
            e.todo_pending,
            // 2026-09-24,分层上下文 v2,spec §3.4:四个新稳定字段参与指纹
            // —— cwd/project/任务/选项数变化触发一次重注入(特性)。
            // 2026-11-11,#172 终审:自由文本字段与渲染同源(压成单行)——
            // 指纹里不得出现裸换行,也不得让分隔符 \u{1f}/\u{1e} 被正文
            // 伪造(否则一条记录能伪装成多条)。
            single_line_opt(e.cwd.as_deref()).unwrap_or_default(),
            single_line_opt(e.project.as_deref()).unwrap_or_default(),
            single_line_opt(e.current_task.as_deref()).unwrap_or_default(),
            e.options_count,
            // 本分支新增:实例代号 / 模型 / 原生摘要同样参与指纹 —— 换代、
            // 换模型、原生态势变化都触发一次重注入。三者同为自由文本,
            // 与 #172 终审同源压平(单行、防分隔符伪造)。
            single_line_opt(e.generation.as_deref()).unwrap_or_default(),
            single_line_opt(e.model.as_deref()).unwrap_or_default(),
            single_line_opt(e.native_summary.as_deref()).unwrap_or_default(),
            e.agy_status.map(AgyTurnStatus::as_str).unwrap_or_default(),
            u8::from(e.read_only),
        );
    }
    s
}

/// 按会话的注入指纹:内容 hash 不变且在刷新间隔内 → 不重复注入。
pub type SituationFingerprintStore = Arc<Mutex<HashMap<String, (u64, Instant)>>>;

pub fn new_situation_fingerprint_store() -> SituationFingerprintStore {
    Arc::new(Mutex::new(HashMap::new()))
}

/// 距上次注入超过该间隔,即使内容不变也重注(刷新「N 分钟前」语义)。
/// 2026-09-29(静默协议 P0,spec §1.3):300s → 600s —— 指纹稳定化后
/// 重注的唯一触发就是本窗口与真实字段变化,窗口拉长直接压低 host
/// 注入回合的频率上限。
pub const SITUATION_REINJECT_AFTER: Duration = Duration::from_secs(600);

/// 指纹判定:输入 `content` 的 hash 不变且在刷新间隔内 → 不重复注入。
/// 调用方负责保证输入只含稳定字段(inject_situation 传
/// situation_fingerprint_input,不是渲染块本身 —— 渲染块带分钟数)。
pub fn should_inject(
    store: &SituationFingerprintStore,
    conversation_id: &str,
    content: &str,
) -> bool {
    should_inject_at(store, conversation_id, content, Instant::now())
}

/// 判定本体,`now` 可注入(2026-09-30 Windows 冷启动 Instant 下溢修复 ——
/// Windows 上 `Instant` 以开机为原点(QPC),冷启动机器 uptime < 600s 时
/// 测试用 `Instant::now() - 600s` 构造过去时刻直接下溢 panic;拆出注入
/// 变体后测试改用「未来时刻当 now」,与 v2.4.0 writer_store /
/// config_edit_grants / auth_tauri 四处同款模式)。
fn should_inject_at(
    store: &SituationFingerprintStore,
    conversation_id: &str,
    content: &str,
    now: Instant,
) -> bool {
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    let hash = hasher.finish();
    let mut map = store.lock().unwrap();
    // 会话轮转防无限增长:超阈值整表清(代价只是下回合重注一次)。
    if map.len() > 256 {
        map.clear();
    }
    match map.get(conversation_id) {
        Some((h, at))
            if *h == hash && now.saturating_duration_since(*at) < SITUATION_REINJECT_AFTER =>
        {
            false
        }
        _ => {
            map.insert(conversation_id.to_string(), (hash, now));
            true
        }
    }
}

/// 从 queue_snapshot 按 target_agent_id 统计 pending 条数。
pub fn todo_counts_by_agent(queue: &[QueueItem]) -> HashMap<String, u32> {
    let mut m = HashMap::new();
    for item in queue {
        if item.state == QueueItemState::Pending {
            *m.entry(item.target_agent_id.clone()).or_insert(0u32) += 1;
        }
    }
    m
}

/// 从 queue 快照取每个 agent 的当前任务(running 条目,seq 最小者;
/// 2026-09-24,分层上下文 v2,spec §3.4)。kaya 自己的派发记录,零抓屏成本。
pub fn current_task_by_agent(queue: &[QueueItem]) -> HashMap<String, String> {
    let mut m: HashMap<String, (u32, String)> = HashMap::new();
    for item in queue {
        if item.state == QueueItemState::Running {
            m.entry(item.target_agent_id.clone())
                .and_modify(|(seq, t)| {
                    if item.seq < *seq {
                        *seq = item.seq;
                        t.clone_from(&item.title);
                    }
                })
                .or_insert((item.seq, item.title.clone()));
        }
    }
    m.into_iter().map(|(k, (_, t))| (k, t)).collect()
}

/// home 折叠(纯函数便于测试):只在路径边界上折叠,
/// `/Users/xy` 不被 `/Users/x` 误吃。(2026-09-24,分层上下文 v2,spec §3.4)
pub fn collapse_home(cwd: &str, home: Option<&str>) -> String {
    let Some(h) = home.filter(|h| !h.is_empty()) else {
        return cwd.to_string();
    };
    if cwd == h {
        return "~".to_string();
    }
    let sep = if h.ends_with(['/', '\\']) { "" } else { "/" };
    let prefix = format!("{h}{sep}");
    if cwd.starts_with(&prefix) {
        return format!("~{}", &cwd[h.len()..]);
    }
    cwd.to_string()
}

/// 组装 + 去重 + 拼接的一站式入口:返回(可能带态势块前缀的)user 文本。
/// queue 快照同时供待办计数与当前任务(2026-09-24,分层上下文 v2,spec
/// §3.4,签名收敛:原 todo_counts 参数删除,调用方不再各自预算)。
pub fn inject_situation(
    registry: &AgentStateRegistry,
    fingerprints: &SituationFingerprintStore,
    conversation_id: &str,
    queue: &[QueueItem],
    user_text: &str,
    locale: Locale,
) -> String {
    inject_situation_with_coordination(
        registry,
        fingerprints,
        conversation_id,
        queue,
        user_text,
        locale,
        None,
    )
}

pub fn inject_situation_with_coordination(
    registry: &AgentStateRegistry,
    fingerprints: &SituationFingerprintStore,
    conversation_id: &str,
    queue: &[QueueItem],
    user_text: &str,
    locale: Locale,
    coordination: Option<&crate::coordination::engine::CoordinationEngine>,
) -> String {
    inject_situation_with_coordination_and_remote(
        registry,
        fingerprints,
        conversation_id,
        queue,
        user_text,
        locale,
        coordination,
        None,
    )
}

/// 支持同时合并本机注册表与 `RemoteAgentBridge` 远程在线实例的态势注入入口。
#[allow(clippy::too_many_arguments)]
pub fn inject_situation_with_coordination_and_remote(
    registry: &AgentStateRegistry,
    fingerprints: &SituationFingerprintStore,
    conversation_id: &str,
    queue: &[QueueItem],
    user_text: &str,
    locale: Locale,
    coordination: Option<&crate::coordination::engine::CoordinationEngine>,
    remote: Option<&dyn crate::remote::peer_agent_access::RemoteAgentBridge>,
) -> String {
    inject_situation_with_coordination_and_remote_with_scrub(
        registry,
        fingerprints,
        conversation_id,
        queue,
        user_text,
        locale,
        coordination,
        remote,
        crate::llm::scrub::ScrubLevel::Strict,
        true,
        true,
    )
}

/// 支持指定当前回合脱敏级别（`scrub_level` / `strict_scrub`）与是否纳入本机只读 AGY 的态势注入入口。
#[allow(clippy::too_many_arguments)]
pub fn inject_situation_with_coordination_and_remote_with_scrub(
    registry: &AgentStateRegistry,
    fingerprints: &SituationFingerprintStore,
    conversation_id: &str,
    queue: &[QueueItem],
    user_text: &str,
    locale: Locale,
    coordination: Option<&crate::coordination::engine::CoordinationEngine>,
    remote: Option<&dyn crate::remote::peer_agent_access::RemoteAgentBridge>,
    scrub_level: crate::llm::scrub::ScrubLevel,
    strict_scrub: bool,
    include_local_agy: bool,
) -> String {
    let now = SystemTime::now();
    let now_ms = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    let read_model = coordination.map(|engine| {
        engine.read_model(registry, queue, chrono::DateTime::<chrono::Utc>::from(now))
    });
    let home = crate::pty::get_home_dir().map(|p| p.to_string_lossy().into_owned());
    let mut snapshots = snapshot(registry);
    if !include_local_agy {
        snapshots.retain(|(_, entry)| entry.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID);
    }
    let mut candidate_counts: HashMap<String, usize> = HashMap::new();
    for (_, entry) in &snapshots {
        if entry.state != AgentRunState::Exited {
            *candidate_counts.entry(entry.agent_id.clone()).or_insert(0) += 1;
        }
    }
    let entries: Vec<SituationEntry> = snapshots
        .into_iter()
        .filter(|(_, e)| e.state != AgentRunState::Exited)
        .map(|(tab_id, e)| {
            build_local_situation_entry(
                tab_id,
                e,
                read_model.as_ref(),
                &candidate_counts,
                queue,
                home.as_deref(),
                now,
            )
        })
        .collect();

    let Some(remote_bridge) = remote else {
        let Some(block) = render_situation(&entries, locale) else {
            return user_text.to_string();
        };
        if !should_inject(
            fingerprints,
            conversation_id,
            &situation_fingerprint_input(&entries),
        ) {
            return user_text.to_string();
        }
        return format!("{}\n\n{}", block, user_text);
    };

    let remote_rows =
        collect_remote_situation_rows(remote_bridge, now_ms, locale, scrub_level, strict_scrub);
    let mut tagged: Vec<TaggedSituationEntry<'_>> =
        Vec::with_capacity(entries.len() + remote_rows.len());
    let local_tag = if locale.is_zh() { "本机" } else { "Local" };
    for entry in &entries {
        tagged.push(TaggedSituationEntry {
            entry,
            device_tag: Some(local_tag.to_string()),
            access_tag: None,
        });
    }
    for row in &remote_rows {
        tagged.push(TaggedSituationEntry {
            entry: &row.entry,
            device_tag: Some(row.device_tag.clone()),
            access_tag: Some(row.access_tag),
        });
    }
    let Some(block) = render_entries_with_tags(&tagged, locale) else {
        return user_text.to_string();
    };
    let mut fp_input = situation_fingerprint_input(&entries);
    append_remote_fingerprint(&mut fp_input, &remote_rows);
    if !should_inject(fingerprints, conversation_id, &fp_input) {
        return user_text.to_string();
    }
    format!("{}\n\n{}", block, user_text)
}

fn build_local_situation_entry(
    tab_id: String,
    e: AgentInstanceState,
    read_model: Option<&crate::coordination::read_model::CoordinationReadModel>,
    candidate_counts: &HashMap<String, usize>,
    queue: &[QueueItem],
    home: Option<&str>,
    now: SystemTime,
) -> SituationEntry {
    let is_agy = e.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID;
    let projection = (!is_agy)
        .then_some(read_model)
        .flatten()
        .and_then(|model| model.instances.iter().find(|item| item.tab_id == tab_id));
    let candidate_count = if is_agy {
        0
    } else {
        candidate_counts.get(&e.agent_id).copied().unwrap_or(0)
    };
    let (todo_pending, current_task) = if is_agy {
        (0, None)
    } else if let Some(projection) = projection {
        (
            projection.pending_count,
            projection
                .current_task
                .as_ref()
                .map(|fact| fact.value.clone()),
        )
    } else {
        (
            todo_count_for_instance(queue, &tab_id, &e.agent_id, candidate_count),
            current_task_for_instance(queue, &tab_id, &e.agent_id, candidate_count),
        )
    };
    SituationEntry {
        native_summary: projection
            .and_then(|p| p.native_observation.as_ref())
            .map(|n| {
                serde_json::json!({
                    "activity": n.activity,
                    "outcome": n.last_turn_observation,
                    "health": n.observation_health,
                    "pending_count": n.pending_requests.len(),
                    "source": n.source,
                    "confidence": n.confidence,
                })
                .to_string()
            }),
        generation: projection.and_then(|projection| {
            projection
                .instance
                .as_ref()
                .map(|instance| instance.generation.clone())
        }),
        model: projection.and_then(|projection| {
            projection
                .actual_model
                .as_ref()
                .map(|fact| fact.value.clone())
        }),
        tab_id,
        minutes_ago: now
            .duration_since(e.last_event_at)
            .unwrap_or_default()
            .as_secs()
            / 60,
        todo_pending,
        permission: e.ui_status.as_ref().and_then(|s| s.permission.clone()),
        context_pct: e.ui_status.as_ref().and_then(|s| s.context_pct),
        cwd: e.cwd.as_deref().map(|c| collapse_home(c, home)),
        project: e.project.clone(),
        current_task,
        options_count: if !is_agy && e.state == AgentRunState::Waiting {
            e.options.len() as u32
        } else {
            0
        },
        agy_status: is_agy.then_some(e.agy_status).flatten(),
        read_only: is_agy,
        agent_id: e.agent_id,
        state: e.state,
        excerpt: e.excerpt,
    }
}

/// 非 Coding 模式下仅注入本机存活 AGY 的只读态势，不暴露其他协作 Agent。
pub fn inject_local_agy_situation(
    registry: &AgentStateRegistry,
    fingerprints: &SituationFingerprintStore,
    conversation_id: &str,
    user_text: &str,
    locale: Locale,
) -> String {
    let now = SystemTime::now();
    let home = crate::pty::get_home_dir().map(|p| p.to_string_lossy().into_owned());
    let empty_counts = HashMap::new();
    let entries: Vec<SituationEntry> = snapshot(registry)
        .into_iter()
        .filter(|(_, e)| {
            e.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID
                && e.state != AgentRunState::Exited
        })
        .map(|(tab_id, e)| {
            build_local_situation_entry(tab_id, e, None, &empty_counts, &[], home.as_deref(), now)
        })
        .collect();
    let Some(block) = render_local_agy_situation(&entries, locale) else {
        return user_text.to_string();
    };
    if !should_inject(
        fingerprints,
        conversation_id,
        &situation_fingerprint_input(&entries),
    ) {
        return user_text.to_string();
    }
    format!("{}\n\n{}", block, user_text)
}

/// 渲染本机存活 AGY 的纯临时只读态势块（不写指纹表、不进入共享会话历史与外部事件）。
pub fn render_live_local_agy_situation_block(
    registry: &AgentStateRegistry,
    locale: Locale,
) -> Option<String> {
    let now = SystemTime::now();
    let home = crate::pty::get_home_dir().map(|p| p.to_string_lossy().into_owned());
    let empty_counts = HashMap::new();
    let entries: Vec<SituationEntry> = snapshot(registry)
        .into_iter()
        .filter(|(_, e)| {
            e.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID
                && e.state != AgentRunState::Exited
        })
        .map(|(tab_id, e)| {
            build_local_situation_entry(tab_id, e, None, &empty_counts, &[], home.as_deref(), now)
        })
        .collect();
    render_local_agy_situation(&entries, locale)
}

struct RemoteSituationRow {
    device_id: String,
    device_tag: String,
    access_tag: &'static str,
    access_code: &'static str,
    entry: SituationEntry,
}

fn scrub_remote_field(
    text: &str,
    strict_scrub: bool,
    scrub_level: crate::llm::scrub::ScrubLevel,
) -> String {
    crate::llm::tools::scrub_remote_single_line(text, strict_scrub, scrub_level)
}

fn collect_remote_situation_rows(
    remote: &dyn crate::remote::peer_agent_access::RemoteAgentBridge,
    now_ms: i64,
    locale: Locale,
    scrub_level: crate::llm::scrub::ScrubLevel,
    strict_scrub: bool,
) -> Vec<RemoteSituationRow> {
    use crate::remote::peer_protocol::PeerAccessMode;
    let zh = locale.is_zh();
    remote
        .list_agents(None)
        .into_iter()
        .filter(|r| {
            r.state != AgentRunState::Exited
                && r.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID
                && r.access_mode != PeerAccessMode::Off
        })
        .map(|r| {
            let dev_id = if crate::remote::peer_protocol::is_valid_peer_id(&r.device_id) {
                r.device_id
            } else {
                let scrubbed = scrub_remote_field(&r.device_id, strict_scrub, scrub_level);
                if scrubbed.is_empty() {
                    single_line_opt(Some(r.device_id.as_str())).unwrap_or(r.device_id)
                } else {
                    scrubbed
                }
            };
            let dev_name = crate::llm::tools::clean_remote_device_name(
                &r.device_name,
                &dev_id,
                strict_scrub,
                scrub_level,
            );
            let device_tag = format!("{dev_name} | device={dev_id}");
            let (access_tag, access_code) = match r.access_mode {
                PeerAccessMode::Control => (if zh { "可控" } else { "control" }, "control"),
                PeerAccessMode::Observe => (if zh { "只读" } else { "observe" }, "observe"),
                PeerAccessMode::Off => ("off", "off"),
            };
            let minutes_ago = ((now_ms.saturating_sub(r.updated_at_ms)).max(0) as u64) / 60_000;
            let native_summary = r.native_observation.as_ref().map(|n| {
                let raw_json = serde_json::json!({
                    "activity": n.activity,
                    "outcome": n.last_turn_observation,
                    "health": n.observation_health,
                    "pending_count": n.pending_permission_count + n.pending_input_count,
                })
                .to_string();
                scrub_remote_field(&raw_json, strict_scrub, scrub_level)
            });
            let (permission, context_pct, model) = match r.status {
                Some(status) => (
                    status
                        .permission
                        .as_deref()
                        .map(|s| scrub_remote_field(s, strict_scrub, scrub_level)),
                    status.context_pct,
                    status
                        .model
                        .as_deref()
                        .map(|s| scrub_remote_field(s, strict_scrub, scrub_level)),
                ),
                None => (None, None, None),
            };
            RemoteSituationRow {
                device_id: dev_id,
                device_tag,
                access_tag,
                access_code,
                entry: SituationEntry {
                    tab_id: scrub_remote_field(&r.pane_id, strict_scrub, scrub_level),
                    agent_id: scrub_remote_field(&r.agent_id, strict_scrub, scrub_level),
                    state: r.state,
                    excerpt: scrub_remote_field(&r.excerpt, strict_scrub, scrub_level),
                    permission,
                    context_pct,
                    minutes_ago,
                    todo_pending: 0,
                    cwd: r
                        .cwd
                        .as_deref()
                        .map(|s| scrub_remote_field(s, strict_scrub, scrub_level)),
                    project: r
                        .project
                        .as_deref()
                        .map(|s| scrub_remote_field(s, strict_scrub, scrub_level)),
                    current_task: None,
                    options_count: if r.state == AgentRunState::Waiting {
                        r.options.len() as u32
                    } else {
                        0
                    },
                    generation: Some(r.generation),
                    model,
                    native_summary,
                    agy_status: None,
                    read_only: false,
                },
            }
        })
        .collect()
}

fn append_remote_fingerprint(out: &mut String, rows: &[RemoteSituationRow]) {
    use std::fmt::Write as _;
    for row in rows {
        let e = &row.entry;
        let _ = write!(
            out,
            "remote\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1e}",
            row.device_id,
            row.device_tag,
            row.access_code,
            e.tab_id,
            e.agent_id,
            e.state.as_str(),
            single_line_opt(e.permission.as_deref()).unwrap_or_default(),
            e.context_pct
                .map(|c| (c / 10).to_string())
                .unwrap_or_default(),
            single_line_opt(e.cwd.as_deref()).unwrap_or_default(),
            single_line_opt(e.project.as_deref()).unwrap_or_default(),
            e.options_count,
            single_line_opt(e.generation.as_deref()).unwrap_or_default(),
            single_line_opt(e.model.as_deref()).unwrap_or_default(),
            single_line_opt(e.native_summary.as_deref()).unwrap_or_default(),
        );
    }
}

fn queue_item_matches_instance(
    item: &QueueItem,
    tab_id: &str,
    agent_id: &str,
    candidate_count: usize,
) -> bool {
    item.target_pane_id.as_deref() == Some(tab_id)
        || (item.target_pane_id.is_none()
            && item.target_agent_id == agent_id
            && candidate_count == 1)
}

fn todo_count_for_instance(
    queue: &[QueueItem],
    tab_id: &str,
    agent_id: &str,
    candidate_count: usize,
) -> u32 {
    queue
        .iter()
        .filter(|item| {
            item.state == QueueItemState::Pending
                && queue_item_matches_instance(item, tab_id, agent_id, candidate_count)
        })
        .count() as u32
}

fn current_task_for_instance(
    queue: &[QueueItem],
    tab_id: &str,
    agent_id: &str,
    candidate_count: usize,
) -> Option<String> {
    queue
        .iter()
        .filter(|item| {
            item.state == QueueItemState::Running
                && queue_item_matches_instance(item, tab_id, agent_id, candidate_count)
        })
        .min_by_key(|item| item.seq)
        .map(|item| item.title.clone())
}

/// 注册表 → 绑定前缀 recent_activity 回填(终审 M2 起远程入口也已接线
/// 共享注册表,设计 §4.2;state → kind 映射对齐前端 agentActivity 的五种
/// 短标签口径)。
pub fn recent_activity_from_registry(
    registry: Option<&AgentStateRegistry>,
    tab_id: &str,
) -> Option<RecentActivity> {
    let map = registry?.lock();
    let e = map.get(tab_id)?;
    if e.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID {
        return None;
    }
    let kind = match e.state {
        AgentRunState::Waiting => "waiting",
        AgentRunState::Idle => "idle",
        AgentRunState::Busy => "busy",
        AgentRunState::Running => "agent_appeared",
        AgentRunState::Exited => "agent_exited",
    };
    let at_ms = e
        .last_event_at
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_millis() as i64;
    Some(RecentActivity {
        kind: kind.to_string(),
        at_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::state_registry::{apply_payload, new_agent_state_registry, AgentRunState};
    use crate::llm::locale::Locale;
    use crate::pty::status_sink::TuiInteractionPayload;
    use std::time::SystemTime;

    fn entry(state: AgentRunState, excerpt: &str) -> SituationEntry {
        SituationEntry {
            tab_id: "t1".into(),
            agent_id: "kimi-code".into(),
            state,
            excerpt: excerpt.into(),
            permission: None,
            context_pct: None,
            minutes_ago: 2,
            todo_pending: 0,
            cwd: None,
            project: None,
            current_task: None,
            options_count: 0,
            generation: None,
            model: None,
            native_summary: None,
            agy_status: None,
            read_only: false,
        }
    }

    #[test]
    fn render_empty_returns_none() {
        assert!(render_situation(&[], Locale::ZhCn).is_none());
    }

    #[test]
    fn render_zh_busy_line_with_all_segments() {
        let mut e = entry(AgentRunState::Busy, "review 子 agent 执行中");
        e.permission = Some("Never Ask".into());
        e.context_pct = Some(20);
        e.todo_pending = 1;
        let s = render_situation(&[e], Locale::ZhCn).unwrap();
        assert!(s.starts_with("[host] 运行中 agent 态势:"));
        assert!(s.contains("kimi-code"));
        assert!(s.contains("忙:review 子 agent 执行中(2 分钟前)"));
        assert!(s.contains("权限 Never Ask"));
        assert!(s.contains("上下文 20%"));
        assert!(s.contains("待办 1 条"));
    }

    #[test]
    fn render_en_and_omit_empty_segments() {
        let s = render_situation(&[entry(AgentRunState::Idle, "")], Locale::En).unwrap();
        assert!(s.starts_with("[host] Live agent roster:"));
        assert!(s.contains("idle (2m ago)"));
        assert!(!s.contains("permission")); // None 段跳过
        assert!(!s.contains("todo")); // 0 跳过
    }

    #[test]
    fn waiting_label_zh() {
        let s =
            render_situation(&[entry(AgentRunState::Waiting, "选 1 或 2")], Locale::ZhCn).unwrap();
        assert!(s.contains("等待确认:选 1 或 2"));
    }

    #[test]
    fn should_inject_dedups_unchanged_content() {
        let store = new_situation_fingerprint_store();
        assert!(should_inject(&store, "c1", "block-A")); // 首次注入
        assert!(!should_inject(&store, "c1", "block-A")); // 内容不变不重复
        assert!(should_inject(&store, "c1", "block-B")); // 内容变化注入
        assert!(should_inject(&store, "c2", "block-A")); // 会话隔离
    }

    #[test]
    fn inject_situation_prepends_and_dedups() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &TuiInteractionPayload {
                kind: "busy",
                tab_id: "t1".into(),
                agent_id: "kimi-code".into(),
                excerpt: "干活".into(),
                options: Vec::new(),
                status: None,
            },
            SystemTime::now(),
        );
        let fp = new_situation_fingerprint_store();
        let out1 = inject_situation(&reg, &fp, "c1", &[], "push", Locale::ZhCn);
        assert!(out1.contains("[host] 运行中 agent 态势:"));
        assert!(out1.ends_with("push"));
        let out2 = inject_situation(&reg, &fp, "c1", &[], "push", Locale::ZhCn);
        assert_eq!(out2, "push"); // 指纹命中,不重复注入
    }

    #[test]
    fn agy_local_is_included_as_read_only_in_model_situation() {
        use crate::pty::agy_status::AgyTurnStatus;

        let registry = new_agent_state_registry();
        crate::agents::state_registry::seed(
            &registry,
            "private-pane",
            crate::agents::catalog::ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        crate::agents::state_registry::set_agy_cwd(
            &registry,
            "private-pane",
            Some("/local-agy-workspace".into()),
        );
        crate::agents::state_registry::set_agy_status(
            &registry,
            "private-pane",
            Some(AgyTurnStatus::Working),
            SystemTime::now(),
        );
        let fingerprints = new_situation_fingerprint_store();
        let prompt_working =
            inject_situation(&registry, &fingerprints, "chat", &[], "push", Locale::En);
        assert!(prompt_working.contains("private-pane"), "{prompt_working}");
        assert!(
            prompt_working.contains("antigravity-cli"),
            "{prompt_working}"
        );
        assert!(prompt_working.contains("read-only"), "{prompt_working}");
        assert!(prompt_working.contains("working"), "{prompt_working}");
        assert!(
            prompt_working.contains("/local-agy-workspace"),
            "{prompt_working}"
        );

        // 指纹命中不重复注入，直到 OSC 状态迁移
        assert_eq!(
            inject_situation(&registry, &fingerprints, "chat", &[], "push", Locale::En),
            "push"
        );
        crate::agents::state_registry::set_agy_status(
            &registry,
            "private-pane",
            Some(AgyTurnStatus::Waiting),
            SystemTime::now(),
        );
        let prompt_waiting =
            inject_situation(&registry, &fingerprints, "chat", &[], "push", Locale::ZhCn);
        assert!(prompt_waiting.contains("只读"), "{prompt_waiting}");
        assert!(prompt_waiting.contains("等待确认"), "{prompt_waiting}");

        // /agents 绑定前缀仍禁止 AGY
        assert!(recent_activity_from_registry(Some(&registry), "private-pane").is_none());

        // IM / Remote SPA 入口传 include_local_agy=false 时必须彻底省略本机 AGY
        let fp_im = new_situation_fingerprint_store();
        let prompt_im = inject_situation_with_coordination_and_remote_with_scrub(
            &registry,
            &fp_im,
            "im-conv",
            &[],
            "push",
            Locale::En,
            None,
            None,
            crate::llm::scrub::ScrubLevel::Strict,
            true,
            false,
        );
        assert_eq!(prompt_im, "push");
    }

    #[test]
    fn inject_local_agy_situation_only_emits_local_agy_without_collaborative_agents() {
        use crate::pty::agy_status::AgyTurnStatus;

        let registry = new_agent_state_registry();
        crate::agents::state_registry::seed(
            &registry,
            "shared-pane",
            "kimi-code",
            AgentRunState::Busy,
            "working on code".into(),
            vec![],
            None,
        );
        crate::agents::state_registry::seed(
            &registry,
            "agy-pane",
            crate::agents::catalog::ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        crate::agents::state_registry::set_agy_status(
            &registry,
            "agy-pane",
            Some(AgyTurnStatus::Done),
            SystemTime::now(),
        );
        let fingerprints = new_situation_fingerprint_store();
        let out = inject_local_agy_situation(&registry, &fingerprints, "chat", "hello", Locale::En);
        assert!(
            out.starts_with("[host] Local read-only AGY status:"),
            "{out}"
        );
        assert!(!out.contains(SITUATION_HEADER_EN), "{out}");
        assert!(out.contains("agy-pane"), "{out}");
        assert!(out.contains("done"), "{out}");
        assert!(out.contains("read-only"), "{out}");
        assert!(!out.contains("shared-pane"), "{out}");
        assert!(!out.contains("kimi-code"), "{out}");

        let out_zh =
            inject_local_agy_situation(&registry, &fingerprints, "chat-zh", "你好", Locale::ZhCn);
        assert!(out_zh.starts_with("[host] 本机只读 AGY 态势:"), "{out_zh}");
        assert!(!out_zh.contains(SITUATION_HEADER_ZH), "{out_zh}");
    }

    #[test]
    fn render_live_local_agy_situation_block_filters_collaborative_and_exited_and_returns_none_when_empty(
    ) {
        use crate::pty::agy_status::AgyTurnStatus;

        let registry = new_agent_state_registry();
        assert!(render_live_local_agy_situation_block(&registry, Locale::En).is_none());

        crate::agents::state_registry::seed(
            &registry,
            "shared-pane",
            "claude-code",
            AgentRunState::Busy,
            "working on code".into(),
            vec![],
            None,
        );
        assert!(render_live_local_agy_situation_block(&registry, Locale::En).is_none());

        crate::agents::state_registry::seed(
            &registry,
            "agy-exited",
            crate::agents::catalog::ANTIGRAVITY_CLI_ID,
            AgentRunState::Exited,
            String::new(),
            vec![],
            None,
        );
        assert!(render_live_local_agy_situation_block(&registry, Locale::En).is_none());

        crate::agents::state_registry::seed(
            &registry,
            "agy-live",
            crate::agents::catalog::ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        crate::agents::state_registry::set_agy_status(
            &registry,
            "agy-live",
            Some(AgyTurnStatus::Waiting),
            SystemTime::now(),
        );
        let en = render_live_local_agy_situation_block(&registry, Locale::En)
            .expect("live local AGY must render");
        assert!(en.starts_with(LOCAL_AGY_SITUATION_HEADER_EN), "{en}");
        assert!(en.contains("agy-live"), "{en}");
        assert!(en.contains("waiting for confirmation"), "{en}");
        assert!(!en.contains("shared-pane"), "{en}");
        assert!(!en.contains("agy-exited"), "{en}");

        // 无指纹抑制，重复调用仍持续返回当前临时态势块。
        let zh = render_live_local_agy_situation_block(&registry, Locale::ZhCn)
            .expect("live local AGY must remain available for next request");
        assert!(zh.starts_with(LOCAL_AGY_SITUATION_HEADER_ZH), "{zh}");
        assert!(zh.contains("等待确认"), "{zh}");
    }

    // v2.4.0 终审 minor-1(2026-09-23):指纹输入排除分钟字段 —— 渲染块
    // 里的「N 分钟前」随分钟滴答变化,若直接 hash 渲染块,去重名存实亡。
    #[test]
    fn inject_situation_minutes_tick_alone_does_not_reinject() {
        let reg = new_agent_state_registry();
        let now = SystemTime::now();
        // minutes_ago = 1
        apply_payload(
            &mut reg.lock(),
            &TuiInteractionPayload {
                kind: "busy",
                tab_id: "t1".into(),
                agent_id: "kimi-code".into(),
                excerpt: "干活".into(),
                options: Vec::new(),
                status: None,
            },
            now - Duration::from_secs(61),
        );
        let fp = new_situation_fingerprint_store();
        let out1 = inject_situation(&reg, &fp, "c1", &[], "push", Locale::ZhCn);
        assert!(out1.contains("(1 分钟前)"), "渲染块照常带分钟数: {out1}");
        // 仅分钟数前进(minutes_ago = 2),稳定字段全同 → 不重注。
        reg.lock().get_mut("t1").unwrap().last_event_at = now - Duration::from_secs(121);
        let out2 = inject_situation(&reg, &fp, "c1", &[], "push", Locale::ZhCn);
        assert_eq!(out2, "push", "仅分钟数变化不得击穿指纹去重");
        // excerpt 变化同样不重注(2026-09-29,P0:excerpt 已移出指纹输入,
        // 高频微变不再补注入回合;渲染块仍带最新 excerpt —— 下次因稳定
        // 字段变化 / 600s 窗口重注时随块刷新)。
        apply_payload(
            &mut reg.lock(),
            &TuiInteractionPayload {
                kind: "busy",
                tab_id: "t1".into(),
                agent_id: "kimi-code".into(),
                excerpt: "换了个活".into(),
                options: Vec::new(),
                status: None,
            },
            now - Duration::from_secs(121),
        );
        let out3 = inject_situation(&reg, &fp, "c1", &[], "push", Locale::ZhCn);
        assert_eq!(out3, "push", "仅 excerpt 变化不得重注: {out3}");
        // 稳定字段变化(permission,经 status_update 落注册表)→ 重注,
        // 且渲染块带最新 excerpt。
        apply_payload(
            &mut reg.lock(),
            &TuiInteractionPayload {
                kind: "status_update",
                tab_id: "t1".into(),
                agent_id: "kimi-code".into(),
                excerpt: String::new(),
                options: Vec::new(),
                status: Some(crate::pty::interaction_watch::AgentUiStatus {
                    permission: Some("Never Ask".into()),
                    ..Default::default()
                }),
            },
            now - Duration::from_secs(121),
        );
        let out4 = inject_situation(&reg, &fp, "c1", &[], "push", Locale::ZhCn);
        assert!(
            out4.contains("换了个活") && out4.contains("Never Ask"),
            "稳定字段变化必须重注并带最新 excerpt: {out4}"
        );
    }

    #[test]
    fn recent_activity_maps_states() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &TuiInteractionPayload {
                kind: "waiting",
                tab_id: "t1".into(),
                agent_id: "kimi-code".into(),
                excerpt: "x".into(),
                options: Vec::new(),
                status: None,
            },
            SystemTime::now(),
        );
        let ra = recent_activity_from_registry(Some(&reg), "t1").unwrap();
        assert_eq!(ra.kind, "waiting");
        assert!(ra.at_ms > 0);
        assert!(recent_activity_from_registry(Some(&reg), "t-unknown").is_none());
        assert!(recent_activity_from_registry(None, "t1").is_none());
    }

    // (2026-09-24,分层上下文 v2,spec §3.4)
    fn queue_item(seq: u32, agent: &str, state: QueueItemState, title: &str) -> QueueItem {
        QueueItem {
            id: format!("q{seq}"),
            seq,
            title: title.into(),
            brief: String::new(),
            state,
            target_agent_id: agent.into(),
            target_pane_id: None,
            target_device_id: None,
            precondition: None,
            fail_reason: None,
            reflection: None,
            fail_cause: None,
        }
    }

    #[test]
    fn current_task_picks_running_min_seq() {
        let q = vec![
            queue_item(2, "kimi-code", QueueItemState::Running, "后派的活"),
            queue_item(1, "kimi-code", QueueItemState::Running, "先派的活"),
            queue_item(3, "kimi-code", QueueItemState::Pending, "排队中"),
            queue_item(4, "codex", QueueItemState::Failed, "失败的"),
        ];
        let m = current_task_by_agent(&q);
        assert_eq!(m["kimi-code"], "先派的活");
        assert!(!m.contains_key("codex")); // 无 running 不出现
    }

    #[test]
    fn multi_instance_agent_only_task_is_unassigned_but_exact_pane_task_survives() {
        let registry = new_agent_state_registry();
        for tab_id in ["pane-1", "pane-2"] {
            apply_payload(
                &mut registry.lock(),
                &TuiInteractionPayload {
                    kind: "busy",
                    tab_id: tab_id.into(),
                    agent_id: "kimi-code".into(),
                    excerpt: "working".into(),
                    options: vec![],
                    status: None,
                },
                SystemTime::now(),
            );
        }
        let queue = vec![queue_item(
            1,
            "kimi-code",
            QueueItemState::Running,
            "agent-only-task",
        )];
        let output = inject_situation(
            &registry,
            &new_situation_fingerprint_store(),
            "conversation-1",
            &queue,
            "push",
            Locale::ZhCn,
        );
        assert!(!output.contains("agent-only-task"));

        let mut exact = queue_item(2, "kimi-code", QueueItemState::Running, "pane-task");
        exact.target_pane_id = Some("pane-1".into());
        let output = inject_situation(
            &registry,
            &new_situation_fingerprint_store(),
            "conversation-2",
            &[exact],
            "push",
            Locale::ZhCn,
        );
        assert_eq!(output.matches("pane-task").count(), 1);
    }

    #[test]
    fn collapse_home_boundary_safe() {
        assert_eq!(collapse_home("/Users/x/proj", Some("/Users/x")), "~/proj");
        // 前缀相似但非路径边界不折叠
        assert_eq!(
            collapse_home("/Users/xy/proj", Some("/Users/x")),
            "/Users/xy/proj"
        );
        assert_eq!(collapse_home("/tmp", None), "/tmp");
    }

    #[test]
    fn render_v2_location_task_and_options_segments() {
        let mut e = entry(AgentRunState::Waiting, "Apply this diff?");
        e.cwd = Some("~/proj".into());
        e.project = Some("文档站".into());
        e.current_task = Some("修登录 bug".into());
        e.options_count = 3;
        let s = render_situation(&[e], Locale::ZhCn).unwrap();
        assert!(s.contains("[文档站 · ~/proj]"), "{s}");
        assert!(s.contains(",任务:修登录 bug"), "{s}");
        assert!(s.contains("3 个选项"), "{s}");
    }

    #[test]
    fn render_v2_omits_empty_new_segments() {
        let s = render_situation(&[entry(AgentRunState::Idle, "")], Locale::En).unwrap();
        assert!(!s.contains('[') || s.contains("[host]")); // 无定位段
        assert!(!s.contains("task:"));
        assert!(!s.contains("options"));
    }

    #[test]
    fn fingerprint_covers_new_stable_fields() {
        let mut a = entry(AgentRunState::Busy, "x");
        a.cwd = Some("~/a".into());
        let mut b = entry(AgentRunState::Busy, "x");
        b.cwd = Some("~/b".into());
        assert_ne!(
            situation_fingerprint_input(&[a]),
            situation_fingerprint_input(&[b]),
            "cwd 变化必须改变指纹(触发一次重注入是特性)"
        );
    }

    // 2026-09-29(静默协议 P0,spec §1.3):excerpt 移出指纹、context_pct
    // 量化 10% 档、重注窗 300s → 600s。
    #[test]
    fn fingerprint_ignores_excerpt_and_quantizes_context_pct() {
        let a = entry(AgentRunState::Busy, "干活中");
        let b = entry(AgentRunState::Busy, "spinner 转了一帧,输出滚了一行");
        assert_eq!(
            situation_fingerprint_input(&[a]),
            situation_fingerprint_input(&[b]),
            "excerpt 已移出指纹输入:高频微变不得击穿去重"
        );
        // 同档(81 与 89 都是 80 档)→ 指纹不变;跨档(89 → 90)→ 变。
        let with_pct = |pct: u32| {
            let mut e = entry(AgentRunState::Busy, "x");
            e.context_pct = Some(pct);
            situation_fingerprint_input(&[e])
        };
        assert_eq!(
            with_pct(81),
            with_pct(89),
            "context_pct 同档(10% 量化)不得改变指纹"
        );
        assert_ne!(
            with_pct(89),
            with_pct(90),
            "context_pct 跨档必须改变指纹(跨档 = 值得一次重注)"
        );
        // None 与 0 档(0-9%)必须可区分(「没数据」≠「0%」)。
        let c_none = entry(AgentRunState::Busy, "x");
        assert_ne!(situation_fingerprint_input(&[c_none]), with_pct(5));
    }

    /// 自由文本字段必须压成单行(2026-11-11,#172 终审)。
    ///
    /// 态势块「整块不含空行」是 `reply_language` 用「到下一个空行为止」
    /// 切机器前缀的边界前提;队列任务标题 / 屏幕摘要 / 路径 / 权限名都可能
    /// 带 CR/LF,会把注入块撕开,残留机器文本参与回答语言判定。
    #[test]
    fn free_text_fields_are_flattened_to_single_line() {
        let mut e = entry(AgentRunState::Busy, "第一行\n第二行");
        e.current_task = Some("任务 A\r\n任务 B".into());
        e.project = Some("proj\n换行".into());
        e.cwd = Some("~/a\n~/b".into());
        e.permission = Some("Never Ask\n".into());
        let s = render_situation(&[e], Locale::ZhCn).unwrap();
        assert!(!s.contains("\n\n"), "态势块不得含空行:\n{s}");
        assert!(!s.contains('\r'), "态势块不得含 CR:\n{s}");
        assert!(s.contains("第一行 第二行"), "摘要换行应压成空格:\n{s}");
        assert!(s.contains("任务 A 任务 B"), "任务标题换行应压成空格:\n{s}");
    }

    /// 压平后为空的字段整段跳过(不留空标签 / 空定位段)。
    #[test]
    fn blank_free_text_fields_are_skipped_entirely() {
        let mut e = entry(AgentRunState::Busy, "   ");
        e.current_task = Some("  \n ".into());
        e.project = Some("".into());
        e.cwd = Some("".into());
        e.permission = Some("".into());
        let s = render_situation(&[e], Locale::ZhCn).unwrap();
        assert!(!s.contains("忙:"), "空白摘要整段跳过:\n{s}");
        assert!(!s.contains("任务"), "空白任务整段跳过:\n{s}");
        assert!(!s.contains("权限"), "空白权限整段跳过:\n{s}");
        assert!(!s.contains("[]"), "空白定位整段跳过:\n{s}");
    }

    /// 指纹输入与渲染同源:压平后的值一致 → 指纹一致。
    #[test]
    fn fingerprint_uses_the_same_flattened_values_as_rendering() {
        let mut a = entry(AgentRunState::Busy, "x");
        a.current_task = Some("任务 A 注入".into());
        let mut b = entry(AgentRunState::Busy, "x");
        b.current_task = Some("任务 A\n注入".into());
        assert_eq!(
            situation_fingerprint_input(&[a]),
            situation_fingerprint_input(&[b]),
            "指纹必须用与渲染同源的压平值"
        );
        // 自由文本不得把分隔符 / 换行带进指纹输入。
        let mut c = entry(AgentRunState::Busy, "x");
        c.current_task = Some("a\u{1e}b\u{1f}c\nd".into());
        let fp = situation_fingerprint_input(&[c]);
        assert!(!fp.contains('\n') && !fp.contains('\r'), "{fp:?}");
        assert_eq!(fp.matches('\u{1e}').count(), 1, "{fp:?}");
        // 每条 15 个字段(master 10 个 + generation/model/native_summary 3 个
        // + agy_status/read_only 2 个)→ 14 个字段分隔符;字段增减时同步本断言。
        assert_eq!(fp.matches('\u{1f}').count(), 14, "{fp:?}");
    }

    #[test]
    fn reinject_window_is_600s() {
        // 重注窗 600s(2026-09-29,300s → 600s):指纹命中但上次注入距今
        // ≥600s 也要重注一次(刷新「N 分钟前」语义)。经 should_inject_at
        // 注入「未来时刻当 now」—— 不再用 `Instant::now() - N s` 构造过去
        // 时刻(2026-09-30:Windows 冷启动机器 uptime < 600s,QPC 原点前
        // 下溢 panic,CI test-rust windows leg 实红)。
        let store = new_situation_fingerprint_store();
        assert!(should_inject(&store, "c1", "block-A"));
        let t0 = Instant::now();
        // 599s 后:仍在窗内 → 不重注。
        assert!(
            !should_inject_at(&store, "c1", "block-A", t0 + Duration::from_secs(599)),
            "窗内不重注"
        );
        // 601s 后:出窗 → 重注。
        assert!(
            should_inject_at(&store, "c1", "block-A", t0 + Duration::from_secs(601)),
            "出窗必须重注"
        );
    }

    struct StubRemoteSituationBridge {
        entries: Vec<crate::remote::peer_agent_access::RemoteAgentEntry>,
    }

    #[async_trait::async_trait]
    impl crate::remote::peer_agent_access::RemoteAgentBridge for StubRemoteSituationBridge {
        fn self_device_id(&self) -> Option<String> {
            Some("01ARZ3NDEKTSV4RRFFQ69G5FAA".into())
        }
        fn list_agents(
            &self,
            _device_id: Option<&str>,
        ) -> Vec<crate::remote::peer_agent_access::RemoteAgentEntry> {
            self.entries.clone()
        }
        fn resolve_remote(
            &self,
            _pane_id: &str,
            _device_id: Option<&str>,
        ) -> crate::remote::peer_agent_access::TargetResolution {
            crate::remote::peer_agent_access::TargetResolution::NotFound
        }
        async fn read_screen(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<
            crate::remote::peer_agent_access::RemoteReadOutput,
            crate::remote::peer_protocol::PeerErrorCode,
        > {
            Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
        }
        async fn read_report(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<
            crate::remote::peer_agent_access::RemoteReadOutput,
            crate::remote::peer_protocol::PeerErrorCode,
        > {
            Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
        }
        async fn write_input(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _input: crate::remote::peer_agent_access::RemoteWriteInput,
        ) -> Result<
            crate::remote::peer_agent_access::RemoteWriteOutcome,
            crate::remote::peer_protocol::PeerErrorCode,
        > {
            Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
        }
        async fn answer_menu(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _key: String,
            _waiting_token: String,
        ) -> Result<(), crate::remote::peer_protocol::PeerErrorCode> {
            Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
        }
        async fn send_grant_decision(
            &self,
            _device_id: &str,
            _grant_id: &str,
            _pane_id: &str,
            _agent_id: &str,
            _generation: &str,
            _approved: bool,
        ) -> Result<(), String> {
            Err("unsupported".into())
        }
    }

    fn remote_entry(
        device_id: &str,
        device_name: &str,
        pane_id: &str,
        agent_id: &str,
        state: AgentRunState,
        access_mode: crate::remote::peer_protocol::PeerAccessMode,
    ) -> crate::remote::peer_agent_access::RemoteAgentEntry {
        crate::remote::peer_agent_access::RemoteAgentEntry {
            device_id: device_id.into(),
            device_name: device_name.into(),
            pane_id: pane_id.into(),
            agent_id: agent_id.into(),
            generation: "gen-secret-99".into(),
            state,
            access_mode,
            excerpt: "line1\n\nline2".into(),
            cwd: Some("/srv/app\nline".into()),
            project: Some("repo\r\nname".into()),
            repo_key: None,
            git_branch: None,
            instance_number: Some(1),
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn inject_situation_with_remote_merges_non_exited_non_agy_and_enforces_single_line() {
        use crate::remote::peer_protocol::PeerAccessMode;
        let reg = new_agent_state_registry();
        crate::agents::state_registry::seed(
            &reg,
            "local-tab",
            "kimi-code",
            AgentRunState::Idle,
            "ok".into(),
            vec![],
            None,
        );
        let bridge = StubRemoteSituationBridge {
            entries: vec![
                remote_entry(
                    "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    "Stu\u{061C}dio\nMac",
                    "remote-tab",
                    "claude-code",
                    AgentRunState::Busy,
                    PeerAccessMode::Control,
                ),
                remote_entry(
                    "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    "Studio Mac",
                    "exited-tab",
                    "codex",
                    AgentRunState::Exited,
                    PeerAccessMode::Control,
                ),
                remote_entry(
                    "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    "Studio Mac",
                    "agy-tab",
                    crate::agents::catalog::ANTIGRAVITY_CLI_ID,
                    AgentRunState::Running,
                    PeerAccessMode::Control,
                ),
                remote_entry(
                    "01ARZ3NDEKTSV4RRFFQ69G5FBW",
                    "Off Mac",
                    "off-tab",
                    "codex",
                    AgentRunState::Running,
                    PeerAccessMode::Off,
                ),
            ],
        };
        let fp = new_situation_fingerprint_store();
        let prompt = inject_situation_with_coordination_and_remote(
            &reg,
            &fp,
            "conv-remote",
            &[],
            "user prompt",
            Locale::ZhCn,
            None,
            Some(&bridge),
        );
        let (block, body) = prompt
            .split_once("\n\n")
            .expect("必须只用一个空行分隔注入块与正文");
        assert_eq!(body, "user prompt");
        assert!(block.contains("[本机] kimi-code(tab local-tab)"), "{block}");
        assert!(
            block.contains(
                "[Studio Mac | device=01ARZ3NDEKTSV4RRFFQ69G5FAV] claude-code(tab remote-tab)"
            ),
            "{block}"
        );
        assert!(!block.contains("exited-tab"));
        assert!(!block.contains("agy-tab"));
        assert!(!block.contains("off-tab"));
        assert!(
            !block.contains("gen-secret-99"),
            "不得泄露 remote generation"
        );
        assert!(
            block.lines().all(|line| !line.is_empty()),
            "态势块整块不得含空行: {block:?}"
        );
    }

    #[test]
    fn inject_situation_scrubs_all_remote_fields_at_strict_level() {
        use crate::llm::scrub::{scrub_text, ScrubLevel};
        use crate::remote::peer_protocol::PeerAccessMode;

        let api_secret = "sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let email = "alice@example.com";

        // 正向基线：Minimal 只脱敏 Tier-0 API key，Strict 才额外脱敏 email
        let base_key_min = scrub_text(api_secret, ScrubLevel::Minimal);
        assert!(base_key_min.text.contains("[REDACTED:anthropic-key]"));
        let base_email_min = scrub_text(email, ScrubLevel::Minimal);
        assert!(!base_email_min.had_redactions);
        let base_email_strict = scrub_text(email, ScrubLevel::Strict);
        assert!(base_email_strict.text.contains("[REDACTED:email]"));

        let mut entry = remote_entry(
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            &format!("Mac {api_secret} {email}"),
            &format!("tab-{api_secret}"),
            "claude-code",
            AgentRunState::Busy,
            PeerAccessMode::Control,
        );
        entry.excerpt = format!("token={api_secret} owner={email}");
        entry.cwd = Some(format!("/srv/{email}/re\u{061C}po"));
        entry.project = Some(format!("proj-{api_secret}"));
        entry.status = Some(crate::pty::interaction_watch::AgentUiStatus {
            permission: Some(format!("ask {email}")),
            context_pct: Some(42),
            model: Some(format!("custom-{api_secret}")),
            ..Default::default()
        });

        let bridge = StubRemoteSituationBridge {
            entries: vec![entry],
        };
        let reg = new_agent_state_registry();

        // 对照组：非 strict + Minimal 保留 email，但仍脱敏 API key
        let fp_min = new_situation_fingerprint_store();
        let prompt_min = inject_situation_with_coordination_and_remote_with_scrub(
            &reg,
            &fp_min,
            "conv-min",
            &[],
            "check status",
            Locale::En,
            None,
            Some(&bridge),
            ScrubLevel::Minimal,
            false,
            true,
        );
        assert!(!prompt_min.contains(api_secret), "{prompt_min}");
        assert!(
            prompt_min.contains(email),
            "Minimal 对照应保留 email: {prompt_min}"
        );

        // Strict（含默认 inject_situation_with_coordination_and_remote 与 Minimal+strict_scrub=true）
        for (conv, strict_via_flag) in [("conv-default", false), ("conv-strict-flag", true)] {
            let fp = new_situation_fingerprint_store();
            let prompt = if strict_via_flag {
                inject_situation_with_coordination_and_remote_with_scrub(
                    &reg,
                    &fp,
                    conv,
                    &[],
                    "check status",
                    Locale::En,
                    None,
                    Some(&bridge),
                    ScrubLevel::Minimal,
                    true,
                    true,
                )
            } else {
                inject_situation_with_coordination_and_remote(
                    &reg,
                    &fp,
                    conv,
                    &[],
                    "check status",
                    Locale::En,
                    None,
                    Some(&bridge),
                )
            };
            assert!(!prompt.contains(api_secret), "{conv}: {prompt}");
            assert!(!prompt.contains("sk-ant-api03"), "{conv}: {prompt}");
            assert!(!prompt.contains(email), "{conv}: {prompt}");
            assert!(!prompt.contains('\u{061C}'), "{conv}: {prompt}");
            assert!(
                prompt.contains("[REDACTED:anthropic-key]"),
                "{conv}: {prompt}"
            );
            assert!(prompt.contains("[REDACTED:email]"), "{conv}: {prompt}");
            assert!(
                prompt.contains("device=01ARZ3NDEKTSV4RRFFQ69G5FAV"),
                "{conv} 有效 ULID 应保留: {prompt}"
            );
        }
    }

    #[test]
    fn remote_situation_scrubs_multiline_env_secret_and_zero_width_split_secrets() {
        use crate::agents::state_registry::new_agent_state_registry;
        use crate::llm::scrub::ScrubLevel;
        use crate::remote::peer_protocol::PeerAccessMode;

        let gh_plain = "ghp_1234567890abcdef1234567890abcdef1234";
        let gh_obf = "ghp_\u{200B}1234567890abcdef1234567890abcdef1234";
        let email_obf = "alice\u{200B}@example.com";
        let env_ex = "ex_tok_991";
        let env_cwd = "cwd_tok_992";
        let env_proj = "proj_tok_993";
        let env_perm = "perm_tok_994";
        let env_model = "mdl_tok_995";

        let mut entry = remote_entry(
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            &format!("Mac {gh_obf} {email_obf}"),
            "tab-obf-1",
            "claude-code",
            AgentRunState::Busy,
            PeerAccessMode::Control,
        );
        entry.excerpt = format!("summary\nMY_TOKEN={env_ex}\n{gh_obf} {email_obf}");
        entry.cwd = Some(format!("/srv/app\nMY_SECRET={env_cwd}"));
        entry.project = Some(format!("proj\nMY_TOKEN={env_proj}"));
        entry.status = Some(crate::pty::interaction_watch::AgentUiStatus {
            permission: Some(format!("ask\nMY_TOKEN={env_perm}")),
            context_pct: Some(50),
            model: Some(format!("gpt\nMY_SECRET={env_model}")),
            ..Default::default()
        });

        let bridge = StubRemoteSituationBridge {
            entries: vec![entry],
        };
        let reg = new_agent_state_registry();
        let fp = new_situation_fingerprint_store();
        let prompt = inject_situation_with_coordination_and_remote_with_scrub(
            &reg,
            &fp,
            "conv-obf-situation",
            &[],
            "status",
            Locale::En,
            None,
            Some(&bridge),
            ScrubLevel::Minimal,
            true,
            true,
        );
        for leaked in [
            gh_plain,
            "ghp_",
            "alice@example.com",
            env_ex,
            env_cwd,
            env_proj,
            env_perm,
            env_model,
        ] {
            assert!(
                !prompt.contains(leaked),
                "远端态势必须清除多行 ENV_VAR_SECRET 与零宽拆分凭据 ({leaked}): {prompt}"
            );
        }
        assert!(prompt.contains("[REDACTED:env-var-secret]"), "{prompt}");
        assert!(prompt.contains("[REDACTED:email]"), "{prompt}");
    }

    #[test]
    fn remote_device_rename_with_same_id_reinjects_and_unchanged_dedups() {
        use crate::agents::state_registry::new_agent_state_registry;
        use crate::remote::peer_protocol::PeerAccessMode;
        use parking_lot::Mutex;

        struct DynamicRemoteBridge {
            entries: Mutex<Vec<crate::remote::peer_agent_access::RemoteAgentEntry>>,
        }

        #[async_trait::async_trait]
        impl crate::remote::peer_agent_access::RemoteAgentBridge for DynamicRemoteBridge {
            fn self_device_id(&self) -> Option<String> {
                Some("01ARZ3NDEKTSV4RRFFQ69G5FAA".into())
            }
            fn list_agents(
                &self,
                _device_id: Option<&str>,
            ) -> Vec<crate::remote::peer_agent_access::RemoteAgentEntry> {
                self.entries.lock().clone()
            }
            fn resolve_remote(
                &self,
                _pane_id: &str,
                _device_id: Option<&str>,
            ) -> crate::remote::peer_agent_access::TargetResolution {
                crate::remote::peer_agent_access::TargetResolution::NotFound
            }
            async fn read_screen(
                &self,
                _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
                _tail_kb: Option<u64>,
                _strict_scrub: bool,
            ) -> Result<
                crate::remote::peer_agent_access::RemoteReadOutput,
                crate::remote::peer_protocol::PeerErrorCode,
            > {
                Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
            }
            async fn read_report(
                &self,
                _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
                _tail_kb: Option<u64>,
                _strict_scrub: bool,
            ) -> Result<
                crate::remote::peer_agent_access::RemoteReadOutput,
                crate::remote::peer_protocol::PeerErrorCode,
            > {
                Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
            }
            async fn write_input(
                &self,
                _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
                _input: crate::remote::peer_agent_access::RemoteWriteInput,
            ) -> Result<
                crate::remote::peer_agent_access::RemoteWriteOutcome,
                crate::remote::peer_protocol::PeerErrorCode,
            > {
                Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
            }
            async fn answer_menu(
                &self,
                _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
                _key: String,
                _waiting_token: String,
            ) -> Result<(), crate::remote::peer_protocol::PeerErrorCode> {
                Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
            }
            async fn send_grant_decision(
                &self,
                _device_id: &str,
                _grant_id: &str,
                _pane_id: &str,
                _agent_id: &str,
                _generation: &str,
                _approved: bool,
            ) -> Result<(), String> {
                Err("unsupported".into())
            }
        }

        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let bridge = DynamicRemoteBridge {
            entries: Mutex::new(vec![remote_entry(
                dev_id,
                "Mac Alpha",
                "remote-tab",
                "claude-code",
                AgentRunState::Busy,
                PeerAccessMode::Control,
            )]),
        };
        let reg = new_agent_state_registry();
        let fp = new_situation_fingerprint_store();

        let p1 = inject_situation_with_coordination_and_remote(
            &reg,
            &fp,
            "conv-rename",
            &[],
            "first turn",
            Locale::En,
            None,
            Some(&bridge),
        );
        assert!(
            p1.contains("[Mac Alpha | device=01ARZ3NDEKTSV4RRFFQ69G5FAV]"),
            "{p1}"
        );

        // 设备名与其它字段不变 -> 精确去重。
        let p2 = inject_situation_with_coordination_and_remote(
            &reg,
            &fp,
            "conv-rename",
            &[],
            "second turn",
            Locale::En,
            None,
            Some(&bridge),
        );
        assert_eq!(p2, "second turn");

        // 同 device_id 设备更名 -> 指纹变化，重新注入带新名称的态势块。
        bridge.entries.lock()[0].device_name = "Mac Beta".into();
        let p3 = inject_situation_with_coordination_and_remote(
            &reg,
            &fp,
            "conv-rename",
            &[],
            "third turn",
            Locale::En,
            None,
            Some(&bridge),
        );
        assert!(
            p3.contains("[Mac Beta | device=01ARZ3NDEKTSV4RRFFQ69G5FAV]"),
            "{p3}"
        );

        // 新名称保持不变 -> 再次去重。
        let p4 = inject_situation_with_coordination_and_remote(
            &reg,
            &fp,
            "conv-rename",
            &[],
            "fourth turn",
            Locale::En,
            None,
            Some(&bridge),
        );
        assert_eq!(p4, "fourth turn");
    }
}
