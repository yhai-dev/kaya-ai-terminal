// B 工作流(2026-08-16):交互等待 watcher 的 Tauri glue。
// 纯状态机在 kaya-core InteractionWatcher;这里只做:每 2s 收集观察
// (常驻网格的实时画面快照尾部 + driving_roster 白名单识别)→ poll →
// 事件 emit 到前端(excerpt 过 scrub)。常驻任务形态照抄
// auth_tauri::spawn_background_refresh(tokio interval 循环)。
// 2026-08-17:快照源 alt-only → 常驻网格(inline TUI 修复)。
// 2026-11-23(Task 5):模式失配诊断改由 kaya-core 的有界 pattern health
// 表驱动(per tab/agent/category,阈值沿用旧 60s=30 轮);glue 只把首次
// 达阈值的上报落一条零正文 `pattern_miss_suspected`(tab_id / agent_id /
// category / misses / rows / cols / reason_code),并把健康快照同步进
// 状态注册表供只读投影与设置页展示。画面在动(busy)不计数,防长任务误报。
// v2.1.10 review 修复(perf):
// - M-perf-2:不再无条件每 2s fork+exec `ps -ax` —— 全部 tab 拿不到
//   前台探测起点时跳过 ps(结果与空快照逐字节等价);连续 30 轮(60s)
//   无白名单 agent 命中后降入慢档(每 5 轮 = 10s 采集一次),任一 tab
//   命中即回 2s 快档。见 slow_gear_skips。
// - M-perf-3:全屏快照渲染(rows×cols → String)移出 history 全局锁
//   —— 锁内只收集 per-tab 网格 Arc 句柄,渲染在锁外进行;该全局锁是
//   dispatcher 线程每 chunk entry.feed() 的热路径锁,旧实现每 2s 一轮
//   N tab 渲染全程持有,造成毛刺式争用。见 collect_observations。
//
// 隐私:excerpt 是终端画面片段,过 scrub_text 同一管道后才 emit;
// 只用于前端本地展示;coding 模式(用户显式开启)例外 —— waiting/idle
// 的 excerpt 会经 host 指令进入 LLM context,见
// docs/superpowers/specs/2026-08-17-coding-mode-design.md §8。
// 2026-10-08(P7):全部 excerpt / 菜单 label / 状态行 / miss_log 出口
// 恒 ScrubLevel::Strict(最激进档),不再读用户输出档位 —— 被动采集的
// 屏幕内容可能经 IM 通知离机,不应被用户档位降级(与 llm_decide 画面
// 摘要恒 Strict 同口径)。

use tauri::{AppHandle, Emitter, Manager};

use kaya_core::agents::catalog::{load_catalog, Catalog, ANTIGRAVITY_CLI_ID};
use kaya_core::agents::instance::InstanceIdentity;
use kaya_core::llm::driving_roster;
use kaya_core::llm::scrub::{scrub_text, ScrubLevel};
use kaya_core::pty::history::TerminalHistoryStore;
use kaya_core::pty::interaction_watch::{
    AgentUiStatus, InteractionEvent, InteractionWatcher, MenuOption, TabObservation,
};
use kaya_core::pty::status_sink::{AgentStatusSink, FanoutAgentStatusSink, TuiInteractionPayload};
use kaya_core::pty::writer_store::TerminalWriterStore;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use crate::agent_observation_commands::{
    feed::{ObservationEdge, ObservationEdgeKind},
    AgentObservationState,
};

// 任务 0-D(2026-09-15):TuiInteractionPayload 已下沉
// kaya_core::pty::status_sink(serde 形状逐字段不变,该模块有 wire
// tripwire 锁死);本文件只保留 sink 的 Tauri/IM 两个 glue 实现与
// watcher 轮询循环。

/// 写路径取 per-pane 写入域的**有界**等待(2026-10-30 review I2)。
///
/// 域被运行时配置整段 picker 操作占着时(预算上限 45s),无期限等待会
/// 把「别的写路径在途」变成「界面卡住」(pane_writer.rs 的 acquire
/// 文档明确要求可能长时间等的调用方改用 acquire_until)。到期即返回
/// 固定码:可见的「正忙」优于无声挂住,且绝不与在途写交叉。
pub(crate) const WRITE_DOMAIN_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// 域竞争的固定错误文案(无用户原文,前端可直接展示)。
pub(crate) const WRITE_DOMAIN_BUSY: &str = "该 pane 正忙(其它写操作在途),请稍后重试";

pub(crate) const AGENT_INPUT_UNSUPPORTED: &str = "agent_input_unsupported";

/// idle 回填通道(2026-08-21):per-tab「当前空闲 + 画面指纹」共享状态。
/// 事件是迁移触发的 —— LLM 长回合期间入队的 idle 超 5min TTL 被前端静默
/// 丢弃后永远丢失(interaction_waiting_now 只回填 waiting)。常驻 watcher
/// loop 在 Idle 事件时记录、Busy/Waiting/Resolved/AgentExited 时清除,
/// interaction_idle_now 命令据此回填「对方跑完了」。
#[derive(Clone, Debug, PartialEq)]
pub struct IdleEntry {
    pub agent_id: String,
    /// 原始(未 scrub)画面摘要;scrub 在查询/emit 时做,与 waiting_now 一致。
    pub excerpt: String,
    /// 连续未出现在本轮观察中的轮数(2026-08-21 review R2 去抖):
    /// observed 中 → 清零;缺失 → +1。≥IDLE_STORE_PRUNE_ROUNDS 才 prune。
    pub missing_rounds: u32,
}

/// `(pane_id, generation)` 滚动基线统一由 `pty_tauri` 在 `SCROLLBACK_APPEND_LOCK` 下维护
/// （严格单向锁序 `SCROLLBACK_APPEND_LOCK -> ... -> ACTIVE_SCROLLBACK_PIPES -> GENERATION_SCROLLBACK_BASELINES`）。
#[cfg(test)]
pub(crate) fn record_generation_scrollback_baseline(tab_id: &str, generation: &str) {
    crate::pty_tauri::record_generation_scrollback_baseline_for_session(
        tab_id, None, generation, None,
    );
}

pub(crate) fn record_generation_scrollback_baseline_for_session(
    tab_id: &str,
    owner_id: Option<&str>,
    generation: &str,
    fg_fd: Option<&kaya_core::pty::FgDetectFd>,
) {
    crate::pty_tauri::record_generation_scrollback_baseline_for_session(
        tab_id, owner_id, generation, fg_fd,
    );
}

#[cfg(test)]
pub(crate) fn generation_scrollback_baseline(tab_id: &str, generation: &str) -> Option<u64> {
    crate::pty_tauri::generation_scrollback_baseline(tab_id, generation)
}

#[cfg(test)]
pub(crate) fn clear_generation_scrollback_baseline(tab_id: &str) {
    crate::pty_tauri::clear_generation_scrollback_baseline(tab_id);
}

/// 仅当当前存储的基线代次等于 `expected_generation` 时才清除滚动基线，
/// 防止旧实例异步退出时误删同 tab 上已启动新实例的基线。
pub(crate) fn clear_generation_scrollback_baseline_if_generation(
    tab_id: &str,
    expected_generation: &str,
) {
    crate::pty_tauri::clear_generation_scrollback_baseline_for_owner(
        tab_id,
        None,
        expected_generation,
    );
}

/// 按 `(owner_id, generation)` 精确条件清理滚动基线，防止旧会话/旧实例异步退出误删新会话基线。
pub(crate) fn clear_generation_scrollback_baseline_for_owner(
    tab_id: &str,
    expected_owner: Option<&str>,
    expected_generation: &str,
) {
    crate::pty_tauri::clear_generation_scrollback_baseline_for_owner(
        tab_id,
        expected_owner,
        expected_generation,
    );
}

#[derive(Default)]
struct ScrollbackGenerationTracker {
    active: std::collections::HashMap<String, (Option<String>, String)>,
    pending_exit: std::collections::HashMap<String, (Option<String>, String)>,
}

impl ScrollbackGenerationTracker {
    #[cfg(test)]
    fn sync_observations(&mut self, observations: &[TabObservation]) {
        self.sync_observations_with_capture(observations, &std::collections::HashMap::new());
    }

    fn sync_observations_with_capture(
        &mut self,
        observations: &[TabObservation],
        captured: &std::collections::HashMap<String, CapturedSafetyObservation>,
    ) {
        for observation in observations {
            let source = captured.get(&observation.tab_id);
            let owner_id = source.and_then(|s| s.owner_id.as_deref());
            let fg_fd = source.and_then(|s| s.fg_fd.as_ref());
            if observation
                .agent_id
                .as_deref()
                .is_some_and(|agent| agent != ANTIGRAVITY_CLI_ID)
            {
                if let Some(instance_gen) = observation.instance_generation.as_deref() {
                    if source.is_some() && owner_id.is_none() {
                        // 真实采集路径中会话已死或与当前 writer 失配（owner_id 缺失），
                        // fail-closed 跳过基线记录，也不覆盖 tracker 中已有的活跃归属。
                        continue;
                    }
                    record_generation_scrollback_baseline_for_session(
                        &observation.tab_id,
                        owner_id,
                        instance_gen,
                        fg_fd,
                    );
                    let current_key = (owner_id.map(str::to_owned), instance_gen.to_owned());
                    let prev_active = self
                        .active
                        .insert(observation.tab_id.clone(), current_key.clone());
                    if let Some((prev_owner, prev_gen)) =
                        prev_active.filter(|prev| prev != &current_key)
                    {
                        clear_generation_scrollback_baseline_for_owner(
                            &observation.tab_id,
                            prev_owner.as_deref(),
                            &prev_gen,
                        );
                        self.pending_exit
                            .insert(observation.tab_id.clone(), (prev_owner, prev_gen));
                    } else if self.pending_exit.get(&observation.tab_id) == Some(&current_key) {
                        self.pending_exit.remove(&observation.tab_id);
                    }
                }
            } else if observation.fg_unknown.is_none() {
                if let Some((prev_owner, prev_gen)) = self.active.remove(&observation.tab_id) {
                    clear_generation_scrollback_baseline_for_owner(
                        &observation.tab_id,
                        prev_owner.as_deref(),
                        &prev_gen,
                    );
                    self.pending_exit
                        .insert(observation.tab_id.clone(), (prev_owner, prev_gen));
                }
            }
        }
    }

    fn clear_missing_tabs(
        &mut self,
        marked: &[(String, String)],
        state_registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    ) {
        for (tab, _) in marked {
            let active_entry = self.active.remove(tab.as_str());
            let pending_entry = self.pending_exit.remove(tab.as_str());
            let mut cleared_any = false;
            if let Some((owner_id, gen_id)) = active_entry {
                clear_generation_scrollback_baseline_for_owner(tab, owner_id.as_deref(), &gen_id);
                cleared_any = true;
            }
            if let Some((owner_id, gen_id)) = pending_entry {
                clear_generation_scrollback_baseline_for_owner(tab, owner_id.as_deref(), &gen_id);
                cleared_any = true;
            }
            if !cleared_any {
                if let Some(expected_gen) =
                    kaya_core::agents::state_registry::entry_snapshot(state_registry, tab)
                        .and_then(|entry| entry.observed_instance_generation)
                {
                    clear_generation_scrollback_baseline_if_generation(tab, &expected_gen);
                }
            }
        }
    }

    fn clear_exited_tabs<'a>(&mut self, exited_tabs: impl IntoIterator<Item = &'a str>) {
        for tab in exited_tabs {
            // 仅消费 pending_exit 中记录的已离场 (owner_id, generation)，
            // 绝不在同 tab 已切到新活跃会话/实例时误删当前基线。
            if let Some((prev_owner, prev_gen)) = self.pending_exit.remove(tab) {
                let still_active = self
                    .active
                    .get(tab)
                    .is_some_and(|(ao, ag)| ao == &prev_owner && ag == &prev_gen);
                if !still_active {
                    clear_generation_scrollback_baseline_for_owner(
                        tab,
                        prev_owner.as_deref(),
                        &prev_gen,
                    );
                }
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    // 检验 runtime 即时投影不会进入含文件读取的常规 watcher 补全路径。
    pub(crate) static STATUS_FALLBACK_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 事件生产入口：计算合并状态**并**记录 coordination facts。
///
/// 只有真实 StatusUpdate / 事件生产路径可以调用它；只读快照（
/// `agent_status_entries` / 冷启动 / remote 读路径）必须用
/// [`compute_finalized_status`]，不得改写事实或时间戳（W2）。
fn finalize_ui_status(
    agent_id: &str,
    tab_id: &str,
    screen: AgentUiStatus,
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    level: ScrubLevel,
) -> AgentUiStatus {
    let finalized = compute_finalized_status(agent_id, tab_id, screen, registry, level);
    record_finalized_facts(registry, tab_id, agent_id, finalized.facts);
    finalized.ui
}

fn record_finalized_facts(
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    facts: kaya_core::coordination::model::InstanceFactSet,
) {
    kaya_core::agents::state_registry::record_coordination_facts(registry, tab_id, agent_id, facts);
}

/// 一次 finalize 的计算结果：合并后的 UI 状态 + 应记录的 coordination facts
/// + **同一次注册表快照**读出的既有事实。
///
/// `existing_facts` 与 `facts` 来自同一快照（`compute_finalized_status`
/// 内部的单次 `entry_snapshot`）：heal 路径用它原样保留 actual_* ——
/// 绝不得在此之后再二次加锁重读注册表（两次快照之间并发的 verified
/// 写入会丢失，None 还可能覆盖 Some）。
struct FinalizedStatus {
    ui: AgentUiStatus,
    facts: kaya_core::coordination::model::InstanceFactSet,
    existing_facts: kaya_core::coordination::model::InstanceFactSet,
}

/// 屏幕来源 runtime 事实的过期时刻（与 `refresh_screen_actual_facts`
/// 共用同一 TTL，避免两处硬编码漂移）。
fn screen_fact_deadline(from: chrono::DateTime<chrono::Utc>) -> chrono::DateTime<chrono::Utc> {
    from + chrono::Duration::seconds(kaya_core::agents::state_registry::SCREEN_ACTUAL_FACT_TTL_SECS)
}

/// 状态行字段的出口加工(2026-09-20):字符串段与 excerpt 同口径过 scrub
/// (模型名等可能来自用户自定义的 agent 配置 / 状态栏文本);屏幕解析不到
/// 模型时经模型库绑定兜底(agent_model_sync::bound_model_display,mtime
/// 缓存,读不到留 None —— 卡片不显示模型段)。
/// 调用约定(v2.3.5 review MAJOR-2):调用方在 parse_ui_status 整体 None
/// 时传 `AgentUiStatus::default()`,绑定兜底不被 parse 门挡住;补完仍全
/// 空(`is_empty`)的由调用方丢弃(快照不携带 / 事件不补发)。
/// 2026-10-14(agent tune):绑定兜底之后再加一层 hook 状态文件兜底
/// (hook_state_fallback)——屏幕解析优先,只补空缺,绝不覆盖。
///
/// **来源优先级(2026-10-29,spec §7)**:实时屏幕解析 > **已验证运行时
/// 状态** > 模型库绑定兜底。已验证运行时状态来自运行时配置执行
/// (registry 的 `verified_runtime_status`)—— 实测 Claude Code 的状态栏
/// 没有模型段,核验过的事实不能因为屏幕没渲染就丢掉;反过来,屏幕这次
/// 解析出了新值,必须立刻盖过旧的核验值。
/// 纯计算：读 registry 快照（verified / 代号 / 既有 actual 事实同源），
/// 合并屏幕 / 已验证 / 库 / hook 兜底并 scrub，**不写 registry**。
///
/// W1：verified 兜底只有「来源仍是 verified_runtime 且值逐字不变」时才复用
/// 既有事实（保留 observed_at / stale_after），否则为本次变化新建事实；
/// 重复发射不会刷新核验时间。
fn compute_finalized_status(
    agent_id: &str,
    tab_id: &str,
    screen: AgentUiStatus,
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    level: ScrubLevel,
) -> FinalizedStatus {
    if agent_id == ANTIGRAVITY_CLI_ID {
        return FinalizedStatus {
            ui: AgentUiStatus::default(),
            facts: Default::default(),
            existing_facts: Default::default(),
        };
    }
    #[cfg(test)]
    STATUS_FALLBACK_CALLS.with(|count| count.set(count.get() + 1));
    use kaya_core::agents::state_registry as sr;
    // 单次快照：读路径绝不回写；verified / 代号 / 既有事实同一时刻读出。
    let snapshot = sr::entry_snapshot(registry, tab_id);
    let verified = snapshot
        .as_ref()
        .and_then(|entry| entry.verified_runtime_status.clone());
    // 既有事实在同一快照内克隆带出（见 FinalizedStatus 注释）。
    let existing_facts = snapshot
        .as_ref()
        .map(|entry| entry.coordination_facts.clone())
        .unwrap_or_default();
    let existing = snapshot.as_ref().map(|entry| &entry.coordination_facts);
    // 模型库绑定兜底(只有 model 段)。
    let fallback = AgentUiStatus {
        model: crate::agent_model_sync::bound_model_display(agent_id),
        ..Default::default()
    };
    let mut merged = sr::merge_runtime_status(Some(&screen), verified.as_ref(), Some(&fallback))
        .unwrap_or_default();
    // hook 状态文件兜底(2026-10-14 agent tune):屏幕解析 / 已验证状态 /
    // 库兜底都没有模型时,或缺 context 时,用 agent-tune 脚本
    // (statusline / hooks / notify / 插件)写回 ~/.kaya/agent-state/ 的
    // 元数据状态补 model / context_pct。两个字段都有值时完全不触发
    // (零 IO);缺的字段才查,且只补缺的。
    if merged.model.is_none() || merged.context_pct.is_none() {
        if let Some(hook) = hook_state_fallback(agent_id) {
            if merged.model.is_none() {
                merged.model = hook.model.clone();
            }
            if merged.context_pct.is_none() {
                merged.context_pct = hook.context_pct.map(u32::from);
            }
        }
    }
    let scrub_opt = |s: Option<String>| s.map(|v| scrub_text(&v, level).text);
    let observed_at = chrono::Utc::now();
    let generation = snapshot
        .as_ref()
        .and_then(|entry| entry.observed_instance_generation.clone());
    let fact = |value: Option<String>,
                source: &str,
                confidence: kaya_core::coordination::model::FactConfidence,
                stale_after: Option<chrono::DateTime<chrono::Utc>>| {
        value.map(|value| kaya_core::coordination::model::Fact {
            value,
            source: source.into(),
            observed_at,
            generation: generation.clone(),
            confidence,
            stale_after,
        })
    };
    // verified 兜底：值未变化时复用既有事实，绝不刷新观察时间 (W1)。
    let verified_fact = |existing_fact: Option<&kaya_core::coordination::model::Fact<String>>,
                         value: Option<String>| {
        value.map(|value| {
            kaya_core::coordination::model::Fact::verified_or_new(
                existing_fact,
                value,
                observed_at,
                generation.clone(),
            )
        })
    };
    use kaya_core::coordination::model::FactConfidence;
    let facts = kaya_core::coordination::model::InstanceFactSet {
        expected_model: fact(
            scrub_opt(fallback.model.clone()),
            "model_library",
            FactConfidence::Declared,
            None,
        ),
        actual_model: if screen.model.is_some() {
            fact(
                scrub_opt(screen.model.clone()),
                "screen",
                FactConfidence::Observed,
                Some(screen_fact_deadline(observed_at)),
            )
        } else {
            verified_fact(
                existing.and_then(|facts| facts.actual_model.as_ref()),
                scrub_opt(verified.as_ref().and_then(|status| status.model.clone())),
            )
        },
        actual_thinking: if screen.thinking.is_some() {
            fact(
                scrub_opt(screen.thinking.clone()),
                "screen",
                FactConfidence::Observed,
                Some(screen_fact_deadline(observed_at)),
            )
        } else {
            verified_fact(
                existing.and_then(|facts| facts.actual_thinking.as_ref()),
                scrub_opt(verified.as_ref().and_then(|status| status.thinking.clone())),
            )
        },
        actual_permission: if screen.permission.is_some() {
            fact(
                scrub_opt(screen.permission.clone()),
                "screen",
                FactConfidence::Observed,
                Some(screen_fact_deadline(observed_at)),
            )
        } else {
            verified_fact(
                existing.and_then(|facts| facts.actual_permission.as_ref()),
                scrub_opt(
                    verified
                        .as_ref()
                        .and_then(|status| status.permission.clone()),
                ),
            )
        },
        // context 事实只记**直接屏幕解析**：merged / hook 兜底值可以继续
        // 进旧 ui_status，但不得写成 actual 事实，否则无法区分「屏幕真的
        // 显示了 context」与「别处补出来的值」（阶段 3，2026-11-23）。
        actual_context_pct: screen
            .context_pct
            .map(|pct| kaya_core::coordination::model::Fact {
                value: pct,
                source: "screen".into(),
                observed_at,
                generation: generation.clone(),
                confidence: FactConfidence::Observed,
                stale_after: Some(screen_fact_deadline(observed_at)),
            }),
        actual_context_detail: fact(
            scrub_opt(screen.context_detail.clone()),
            "screen",
            FactConfidence::Observed,
            Some(screen_fact_deadline(observed_at)),
        ),
    };
    FinalizedStatus {
        ui: AgentUiStatus {
            model: scrub_opt(merged.model),
            thinking: scrub_opt(merged.thinking),
            permission: scrub_opt(merged.permission),
            context_pct: merged.context_pct,
            context_detail: scrub_opt(merged.context_detail),
        },
        facts,
        existing_facts,
    }
}

/// runtime 即时事件只读 registry 内存，不触发模型库/hook 文件补全。
/// 本次核验字段覆盖先前 ui_status；未改字段沿用当前实例的内存状态。
/// 常规 watcher 的屏幕优先、库/hook 兜底仍由 finalize_ui_status 负责。
pub(crate) fn finalize_ui_status_for_registry(
    agent_id: &str,
    tab_id: &str,
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    level: ScrubLevel,
) -> AgentUiStatus {
    use kaya_core::agents::state_registry as sr;
    let Some(entry) = sr::entry_snapshot(registry, tab_id)
        .filter(|entry| entry.agent_id == agent_id && entry.state != sr::AgentRunState::Exited)
    else {
        return AgentUiStatus::default();
    };
    let mut merged = entry.ui_status.unwrap_or_default();
    if let Some(verified) = entry.verified_runtime_status {
        if verified.model.is_some() {
            merged.model = verified.model;
        }
        if verified.thinking.is_some() {
            merged.thinking = verified.thinking;
        }
        if verified.permission.is_some() {
            merged.permission = verified.permission;
        }
    }
    let scrub_opt = |s: Option<String>| s.map(|v| scrub_text(&v, level).text);
    AgentUiStatus {
        model: scrub_opt(merged.model),
        thinking: scrub_opt(merged.thinking),
        permission: scrub_opt(merged.permission),
        context_pct: merged.context_pct,
        context_detail: scrub_opt(merged.context_detail),
    }
}

/// hook 状态兜底的 TTL 缓存:watcher 2s tick 的事件出口与快照都会走
/// finalize_ui_status,latest_hook_state 是「扫目录 + 逐文件读 JSON」,
/// 不能每轮多次扫盘。TTL 8s(状态文件由 statusline 渲染 / hook 事件
/// 高频刷新,8s 延迟对卡片展示不可感知)。缓存键含 kaya_home 路径:
/// 测试注入 tempdir HOME 时互不污染(与 bound_model_display 的
/// mtime 缓存同风格)。
const HOOK_STATE_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(8);

type HookStateCacheKey = (std::path::PathBuf, String);
type HookStateCacheEntry = (
    std::time::Instant,
    Option<kaya_core::agents::state_files::AgentHookState>,
);
static HOOK_STATE_CACHE: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<HookStateCacheKey, HookStateCacheEntry>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

/// 读该 agent 最新 hook 状态(TTL 缓存;读不到 / kaya_home 解析失败 →
/// None,与「读不到就不显示」的兜底语义一致,绝不上抛进 watcher 热路径)。
///
/// cwd 传 None:TabObservation 不带 per-tab cwd(OSC 7 cwd 在
/// state_registry,与 finalize_ui_status 的多个调用点不同层,穿线侵入
/// 大),state_files 会回落该 agent 最新一条 —— 状态文件按 session 分
/// 文件,同 agent 多开时取最新,对卡片状态行是可接受的近似(侵入最小
/// 方案,2026-10-14)。
fn hook_state_fallback(agent_id: &str) -> Option<kaya_core::agents::state_files::AgentHookState> {
    let kaya_home = kaya_core::data_root::kaya_root()?;
    let key = (kaya_home, agent_id.to_string());
    {
        let cache = HOOK_STATE_CACHE.lock();
        if let Some((at, cached)) = cache.get(&key) {
            if at.elapsed() < HOOK_STATE_CACHE_TTL {
                return cached.clone();
            }
        }
    }
    let fresh = kaya_core::agents::state_files::latest_hook_state(&key.0, agent_id, None);
    HOOK_STATE_CACHE
        .lock()
        .insert(key, (std::time::Instant::now(), fresh.clone()));
    fresh
}

pub type InteractionIdleStore = Arc<std::sync::Mutex<std::collections::HashMap<String, IdleEntry>>>;

/// idle 记录 prune 去抖阈值(2026-08-21 review R2):连续 ≥2 轮未观察
/// 才删。单轮 live_snapshot/ps 瞬时失败会让活着的 tab 本轮不出现——
/// 旧实现按本轮 observed 直接 retain,而 watcher 同一段空闲只报一次
/// (idle_armed=false),删了永远无法补偿(纯数据丢失路径);tab 真关闭
/// 时 2 轮 × 2s ≈ 4s 内也会被 prune,无泄漏放大。
const IDLE_STORE_PRUNE_ROUNDS: u32 = 2;

/// watcher 每轮事件 → idle 共享状态更新(纯函数,单测入口)。
/// observed 传本轮观察到的 tab 集合:消失的 tab 先累计 missing_rounds、
/// 连续 ≥IDLE_STORE_PRUNE_ROUNDS 轮未观察才 prune(tab-gone 不产生任何
/// 事件,靠这里防泄漏/防 stale 回填)。
fn update_idle_store(
    store: &mut std::collections::HashMap<String, IdleEntry>,
    events: &[InteractionEvent],
    observed: &std::collections::HashSet<&str>,
) {
    // 去抖 prune(2026-08-21 review R2):先按本轮 observed 更新缺失轮数,
    // 再按阈值裁剪 —— 单轮采样失败不丢 idle 回填,连续缺失才是真消失。
    for (tab_id, entry) in store.iter_mut() {
        entry.missing_rounds = if observed.contains(tab_id.as_str()) {
            0
        } else {
            entry.missing_rounds.saturating_add(1)
        };
    }
    store.retain(|_, entry| entry.missing_rounds < IDLE_STORE_PRUNE_ROUNDS);
    for evt in events {
        match evt {
            InteractionEvent::Idle {
                tab_id,
                agent_id,
                excerpt,
            } => {
                store.insert(
                    tab_id.clone(),
                    IdleEntry {
                        agent_id: agent_id.clone(),
                        excerpt: excerpt.clone(),
                        missing_rounds: 0,
                    },
                );
            }
            // 画面重新活动 / 开始等待决策 / 等待解除 / agent 退出:
            // 「空闲」事实被推翻,清除记录(busy 覆盖 idle→busy 迁移)。
            InteractionEvent::Busy { tab_id, .. }
            | InteractionEvent::Waiting { tab_id, .. }
            | InteractionEvent::Resolved { tab_id }
            | InteractionEvent::AgentExited { tab_id, .. } => {
                store.remove(tab_id);
            }
            // appeared 无需处理:前任 agent 的 Exited 已清过。
            InteractionEvent::AgentAppeared { .. } => {}
            // 状态栏解析变化(2026-09-20)不推翻也不证实「空闲」事实,
            // idle 回填记录不动。
            InteractionEvent::StatusUpdate { .. } => {}
        }
    }
}

/// 轮询节奏的单一来源在 kaya-core(`OBSERVATION_POLL_INTERVAL`),
/// 失配窗口(60s)也由同一常量派生 —— 这里只做单位换算,不再硬编码 2s。
const POLL_INTERVAL_SECS: u64 =
    kaya_core::pty::interaction_watch::OBSERVATION_POLL_INTERVAL.as_secs();

/// 测试夹具用的原始尾部行数:生产路径的尾部口径一律取 kaya-core 的
/// `OBSERVATION_TAIL_LINES`(本常量只是同一值的测试别名)。
#[cfg(test)]
const TAIL_LINES: usize = kaya_core::pty::interaction_watch::OBSERVATION_TAIL_LINES;

/// v2.1.10 review 修复(M-perf-2):连续无白名单 agent 命中达到该轮数
/// (×2s = 60s)后,watcher 降入慢档 —— 见 slow_gear_skips。
const SLOW_GEAR_AFTER_ROUNDS: u32 = 30;
/// 慢档节流比:每 5 轮(2s×5 = 10s)做一次完整采集,其余轮直接跳过。
const SLOW_GEAR_DIVISOR: u32 = 5;

/// 慢档节流判定(v2.1.10 review 修复,M-perf-2;纯函数,单测入口)。
/// 背景:旧实现只要任一 tab 有过输出,常驻 watcher 每 2s 无条件
/// fork+exec 一次 `ps -ax`(unix;Windows 是 sysinfo 全量枚举)——
/// 贯穿 app 生命,即使没有任何 tab 在跑 agent,周期性的子进程拉起
/// 阻止 CPU 深睡眠。改为:连续 SLOW_GEAR_AFTER_ROUNDS 轮没有任何 tab
/// 命中白名单前台 agent 后,每 SLOW_GEAR_DIVISOR 轮才做一次完整采集
/// (ps 快照 + 全屏渲染),其余轮整个跳过。跳过的轮不 poll watcher:
/// 没有 agent 运行时不存在 waiting/idle 命中(判定都以 agent_id 命中
/// 为前提),语义兼容;agent 退出 / idle 收尾等迁移最迟在下一个活跃
/// 轮(≤10s)补发。任一轮命中 agent 立即清零回 2s 快档(计数在
/// spawn_interaction_watcher 循环里)。已知 tradeoff:慢档期间新启动
/// 的 agent 最迟 ~10s 才被识别(agent_appeared 事件延迟);无 agent
/// 期间 tab 关闭的 idle 回填 prune 从 ~4s 放宽到 ~20s(2 个活跃轮)。
fn slow_gear_skips(no_agent_rounds: u32) -> bool {
    no_agent_rounds >= SLOW_GEAR_AFTER_ROUNDS && !no_agent_rounds.is_multiple_of(SLOW_GEAR_DIVISOR)
}

/// 正常扫描可吸收提示。慢档只在原 tick 且距上次完整扫描至少一个周期时消费。
fn take_launch_scan_hint(hint: &AtomicBool, slow_skip: bool, scan_age: Option<Duration>) -> bool {
    if !slow_skip {
        hint.store(false, Ordering::Release);
        return false;
    }
    if scan_age.is_some_and(|age| age < Duration::from_secs(POLL_INTERVAL_SECS)) {
        return false;
    }
    hint.swap(false, Ordering::AcqRel)
}

// isolated-test 唯一只读调度诊断：记录真实 watcher 轮次，不改调度。
// 扫描进行时不能以此前慢档快照证明当前状态；进程未启动或锁中毒返回 None。
#[cfg(feature = "isolated-test")]
struct VerifyWatcherGearState {
    no_agent_rounds: u32,
    in_progress: bool,
    tick_at: Option<std::time::Instant>,
    scan_seq: Option<u64>,
}
#[cfg(feature = "isolated-test")]
impl Default for VerifyWatcherGearState {
    fn default() -> Self {
        Self {
            no_agent_rounds: 0,
            in_progress: false,
            tick_at: None,
            scan_seq: Some(0),
        }
    }
}

#[cfg(feature = "isolated-test")]
#[derive(serde::Serialize)]
pub(crate) struct VerifyWatcherGearSnapshot {
    mode: &'static str,
    no_agent_rounds: u32,
    in_progress: bool,
    tick_age_ms: u64,
    scan_seq: String,
}

#[cfg(feature = "isolated-test")]
impl VerifyWatcherGearState {
    fn scan_started(&mut self, now: std::time::Instant) -> Option<u64> {
        self.in_progress = true;
        self.tick_at = Some(now);
        self.scan_seq = self.scan_seq.and_then(|value| value.checked_add(1));
        self.scan_seq
    }
    fn tick_completed(&mut self, no_agent_rounds: u32, now: std::time::Instant) {
        self.no_agent_rounds = no_agent_rounds;
        self.in_progress = false;
        self.tick_at = Some(now);
    }
    fn snapshot(&self, now: std::time::Instant) -> Option<VerifyWatcherGearSnapshot> {
        let age = now.checked_duration_since(self.tick_at?)?.as_millis();
        Some(VerifyWatcherGearSnapshot {
            mode: if self.no_agent_rounds >= SLOW_GEAR_AFTER_ROUNDS {
                "slow"
            } else {
                "fast"
            },
            no_agent_rounds: self.no_agent_rounds,
            in_progress: self.in_progress,
            tick_age_ms: u64::try_from(age).ok()?,
            scan_seq: self.scan_seq?.to_string(),
        })
    }
}

#[cfg(feature = "isolated-test")]
static VERIFY_WATCHER_GEAR: std::sync::Mutex<VerifyWatcherGearState> =
    std::sync::Mutex::new(VerifyWatcherGearState {
        no_agent_rounds: 0,
        in_progress: false,
        tick_at: None,
        scan_seq: Some(0),
    });

/// 同步短锁：禁止新扫描起步，供负例只读证明原子读取 feed 与 tracker。
/// 闭包不能执行 I/O、等待或重新进入 watcher gear。
#[cfg(feature = "isolated-test")]
pub(crate) fn with_completed_slow_scan<T>(read: impl FnOnce(u64) -> Option<T>) -> Option<T> {
    let gear = VERIFY_WATCHER_GEAR.lock().ok()?;
    if gear.in_progress || gear.no_agent_rounds < SLOW_GEAR_AFTER_ROUNDS {
        return None;
    }
    read(gear.scan_seq?)
}

/// 仅完整 isolated-test 身份可读取；无源内容、无控制参数、无状态变更。
#[cfg(feature = "isolated-test")]
#[tauri::command]
pub(crate) fn verify_watcher_gear(app: AppHandle) -> Option<VerifyWatcherGearSnapshot> {
    let mut gate = crate::isolated_test::current_gate();
    gate.profile =
        crate::auth_region::worktree_profile_id(&app.config().identifier).map(str::to_string);
    if !crate::isolated_test::in_memory_backend_allowed(&gate) {
        return None;
    }
    VERIFY_WATCHER_GEAR
        .lock()
        .ok()?
        .snapshot(std::time::Instant::now())
}

/// `pattern_miss_suspected` 的日志载荷(Task 5 起由
/// [`PatternHealthReport`] 构造):**只含固定诊断字段**,零正文、零
/// pattern 原文、零版本推断。抽成纯函数以便单测锁 key 集合。
fn pattern_miss_log_payload(
    report: &kaya_core::pty::interaction_watch::PatternHealthReport,
) -> serde_json::Value {
    serde_json::json!({
        "event": "pattern_miss_suspected",
        "tab_id": report.tab_id,
        "agent_id": report.agent_id,
        "category": report.category,
        "misses": report.misses,
        "rows": report.rows,
        "cols": report.cols,
        "reason_code": report.reason_code,
    })
}

/// 一轮采集:存活 tab 的实时画面快照尾部 + 白名单前台识别(ps 一次,
/// N tab 共享)。常驻 watcher 与 interaction_waiting_now 命令共用同一条
/// 链,保证「主动查询看到的」与「事件推送的」判定一致。
///
/// 2026-08-17 修复:快照源从 alt-only 的 screen_snapshot 换成常驻网格
/// 的 live_snapshot —— kimi-code / claude-code 均 inline 渲染(不发
/// ?1049h),旧过滤条件下 watcher 永远观测不到任何 tab。
/// v2.1.10(M-perf-3):访问通道换成 live_grid_handle(Arc 句柄),渲染
/// 移到 history 全局锁外,语义不变。
pub(crate) fn collect_observations(
    history: &TerminalHistoryStore,
    writers: &TerminalWriterStore,
    catalog: &Catalog,
) -> Vec<TabObservation> {
    collect_observations_with_capture(history, writers, catalog, None, None).0
}

struct CapturedSafetyObservation {
    at: std::time::Instant,
    fingerprint: String,
    ticket: Option<kaya_core::agents::state_registry::SafetyObservationCapture>,
    writer_epoch: Option<String>,
    #[cfg(feature = "isolated-test")]
    negative_writer_epoch: Option<String>,
    #[cfg(feature = "isolated-test")]
    negative_process_before: Option<crate::verify_cold_negative::ProcessIdentity>,
    #[cfg(feature = "isolated-test")]
    negative_process_after: Option<crate::verify_cold_negative::ProcessIdentity>,
    foreground_start_verified: bool,
    grid_alive: Arc<std::sync::atomic::AtomicBool>,
    cwd_revision: u64,
    // 外层 None 表示未采样；内层 None 表示已采样但目录未知。
    sampled_cwd: Option<Option<String>>,
    /// 与 `source.grid_alive` 指针匹配时的当前 PTY 会话归属 ID（`domain.registration_id()`）。
    owner_id: Option<String>,
    /// 已脱离 `TerminalWriterStore` 锁的 PTY 探测句柄（供 Unix `ioctl(FIONREAD)` 排空核验）。
    fg_fd: Option<kaya_core::pty::FgDetectFd>,
}

const UNKNOWN_CWD_RESAMPLE_INTERVAL: Duration = Duration::from_secs(2);
const CONFIRMED_CWD_RESAMPLE_INTERVAL: Duration = Duration::from_secs(12);

#[derive(Default)]
struct CwdSampleTracker {
    last_sampled: std::collections::HashMap<(String, String), std::time::Instant>,
}

impl CwdSampleTracker {
    fn due(
        &self,
        tab_id: &str,
        generation: &str,
        cwd_confirmed: bool,
        now: std::time::Instant,
    ) -> bool {
        let interval = if cwd_confirmed {
            CONFIRMED_CWD_RESAMPLE_INTERVAL
        } else {
            UNKNOWN_CWD_RESAMPLE_INTERVAL
        };
        self.last_sampled
            .get(&(tab_id.to_owned(), generation.to_owned()))
            .is_none_or(|sampled_at| now.saturating_duration_since(*sampled_at) >= interval)
    }

    fn record(&mut self, tab_id: &str, generation: &str, now: std::time::Instant) {
        self.last_sampled
            .insert((tab_id.to_owned(), generation.to_owned()), now);
    }

    fn retain_active(&mut self, observations: &[TabObservation]) {
        self.last_sampled.retain(|(tab_id, generation), _| {
            observations.iter().any(|obs| {
                obs.tab_id == *tab_id
                    && obs.instance_generation.as_deref() == Some(generation.as_str())
            })
        });
    }
}

fn should_sample_observed_cwd(
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    generation: &str,
    local_revision: u64,
    cwd_tracker: Option<&CwdSampleTracker>,
    now: std::time::Instant,
) -> bool {
    registry.lock().get(tab_id).is_none_or(|entry| {
        if !entry.matches_cwd_owner(agent_id, generation)
            || entry.observed_cwd_revision != Some(local_revision)
        {
            return true;
        }
        cwd_tracker.is_some_and(|tracker| tracker.due(tab_id, generation, entry.cwd.is_some(), now))
    })
}

fn collect_observations_with_capture(
    history: &TerminalHistoryStore,
    writers: &TerminalWriterStore,
    catalog: &Catalog,
    registry: Option<&kaya_core::agents::state_registry::AgentStateRegistry>,
    projects: Option<&kaya_core::coordination::project::ProjectRegistry>,
) -> (
    Vec<TabObservation>,
    std::collections::HashMap<String, CapturedSafetyObservation>,
) {
    collect_observations_with_capture_at(
        history,
        writers,
        catalog,
        registry,
        projects,
        None,
        std::time::Instant::now(),
    )
}

fn collect_observations_with_capture_at(
    history: &TerminalHistoryStore,
    writers: &TerminalWriterStore,
    catalog: &Catalog,
    registry: Option<&kaya_core::agents::state_registry::AgentStateRegistry>,
    projects: Option<&kaya_core::coordination::project::ProjectRegistry>,
    mut cwd_tracker: Option<&mut CwdSampleTracker>,
    now: std::time::Instant,
) -> (
    Vec<TabObservation>,
    std::collections::HashMap<String, CapturedSafetyObservation>,
) {
    // 1) 短锁收集存活 tab 的常驻网格句柄(map 锁内只做句柄快照的
    //    Arc clone —— 锁序不变量(2026-10-04,C3):永不持 map 锁等
    //    entry 锁;entry 逐个在 map 锁外 lock,drain panic / 取 grid
    //    句柄都在 entry 锁内,渲染仍在 entry 锁外的 grid 锁内);
    //    无输出的 tab(网格未建,无句柄)跳过。
    //    v2.1.10 review 修复(M-perf-3):旧实现在这把每个 tab 的
    //    live_snapshot()(rows×cols 全屏 → String,每 tab ~10KB 分配)
    //    全部跑在 history 全局锁内 —— 同一把锁是 dispatcher 线程每
    //    chunk entry.feed() 的热路径锁,watcher 每 2s 一轮 N tab 渲染
    //    全程持有,造成毛刺式争用。现在渲染移到锁外,逐 tab 锁各自的
    //    网格(per-tab parking_lot::Mutex):渲染期间只挡本 tab 自己的
    //    feed,其它 tab 不受影响。锁序:store map → entry → grid
    //    (与 feed / set_size / terminal_read 同向;这里先放 map/entry
    //    锁再锁 grid,无反向持锁路径,不会死锁)。
    //    2026-09-11 review:drain snapshot 路径的 vt100 panic ——
    //    feed/set_size 正常路径已带出,这里兜「静止 TUI 不再产出
    //    stdout、pending 永远不会被取走」的漏网快照 panic。
    let grids = {
        let mut grids = Vec::new();
        let entries: Vec<_> = match history.lock() {
            Ok(g) => g.iter().map(|(id, e)| (id.clone(), e.clone())).collect(),
            Err(_) => Vec::new(),
        };
        for (id, entry) in entries {
            let Ok(mut e) = entry.lock() else {
                continue;
            };
            if !e.alive.load(std::sync::atomic::Ordering::SeqCst) {
                continue;
            }
            if let Some(p) = e.drain_screen_panic() {
                crate::pty_tauri::note_screen_panic(&id, p);
            }
            if let Some(grid) = e.live_grid_handle() {
                grids.push((id, grid, e.alive.clone(), e.cwd_revision()));
            }
        }
        grids
    };
    // 锁外渲染(重活):每 tab 在同一把 grid 锁内渲染**一次**结构化观察
    // 帧(逐行正文 + 光标 + 尺寸 + 背景样式 + resize 代际,单次渲染 pass),
    // legacy screen_tail 由该帧派生 —— 不再先 snapshot() 再拼样式。
    // 2026-09-17(E19):resize 代际随帧在同一把 grid 锁内一并读出
    // —— watcher 据此把「hash 变了但伴随 resize」的轮次按静止处理;
    // 同锁读取保证「tail 变化 ↔ resize」的归因之间没有竞态窗口
    // (锁外先取快照再读代际,中间可能插进一次新 resize)。
    // 安全观察指纹路径保持独立:grid.input_snapshot() 是它自己的
    // 专用输入证明,不被本帧替代。
    let tails: Vec<(
        String,
        kaya_core::pty::screen_frame::ScreenFrame,
        Option<InstanceIdentity>,
        CapturedSafetyObservation,
    )> = grids
        .into_iter()
        .map(|(id, grid, grid_alive, cwd_revision)| {
            // 先登记原Arc在途票，随后native/FG/grid读取期间不持registry锁。
            let ticket = registry.map(|registry| {
                if let Some(projects) = projects {
                    kaya_core::agents::state_registry::begin_safety_observation_capture_with_projects(registry, &id, projects)
                } else {
                    kaya_core::agents::state_registry::begin_safety_observation_capture(registry, &id)
                }
            });
            let writer_epoch = registry.and_then(|_| writers.observation_writer_epoch(&id, &grid_alive));
            let before = kaya_core::agents::instance::foreground_instance(writers, &id, catalog);
            let mut grid = grid.lock();
            let captured_at = std::time::Instant::now();
            let frame = grid.observation_frame(captured_at);
            let resize = frame.resize_generation;
            let frame_fingerprint = grid.input_snapshot().observation_fingerprint(resize);
            (
                id,
                frame,
                before,
                CapturedSafetyObservation {
                    at: captured_at,
                    fingerprint: frame_fingerprint,
                    ticket,
                    writer_epoch,
                    #[cfg(feature = "isolated-test")]
                    negative_writer_epoch: None,
                    #[cfg(feature = "isolated-test")]
                    negative_process_before: before.map(|v| crate::verify_cold_negative::ProcessIdentity {pid: v.pid, started_at: v.started_at}),
                    #[cfg(feature = "isolated-test")]
                    negative_process_after: None,
                    foreground_start_verified: false,
                    grid_alive,
                    cwd_revision,
                    sampled_cwd: None,
                    owner_id: None,
                    fg_fd: None,
                },
            )
        })
        .collect();
    if tails.is_empty() {
        return (Vec::new(), Default::default());
    }
    // 2) 白名单前台识别(锁外)
    let mut captured = std::collections::HashMap::new();
    let ids: Vec<String> = tails.iter().map(|(id, _, _, _)| id.clone()).collect();
    let pgids = driving_roster::foreground_pgids(writers, &ids);
    // v2.1.10 review 修复(M-perf-2):全部 tab 都拿不到前台探测起点
    // (没注册过 writer 句柄 / tcgetpgrp 失败 / Windows 无 shell pid)
    // 时,ps 快照不可能改变结果 —— pgid=None 的输入恒产出 fg_unknown
    // (no_fg_handle),与传空快照逐字节等价。跳过这次 fork+exec
    // (unix)/ sysinfo 全量枚举(windows)。
    let ps_rows = if pgids.iter().any(Option::is_some) {
        driving_roster::ps_snapshot()
    } else {
        Vec::new()
    };
    #[cfg(unix)]
    let mut cwd_checks = Vec::new();
    // cfg!(windows):ConPTY 无前台进程组,foreground_pgids 返回的是
    // 会话 shell 子树根 pid,匹配语义随之切到子树 BFS(2026-08-26)。
    // 2026-10-01:逐 tab 三态识别(running::match_foreground_verbose)——
    // 「确认无 agent」(fg 解析到真实进程链、无白名单)与「识别不确定」
    // (陈旧 fg pgid / 祖先链断链 / ps 快照空洞 / 无探测句柄)分流;
    // 后者进 TabObservation.fg_unknown,watcher 整轮跳过,不再被当成
    // 退出证据去抖(2026-10-01 实测:kimi 2.1.1 启动期的识别空洞 90s
    // 内抖出 5 次 Exited/Appeared,侧栏实例号 #1→#5 虚增)。
    let observations: Vec<TabObservation> = tails
        .into_iter()
        .zip(pgids)
        .map(|((tab_id, frame, before, mut source), pgid)| {
            use kaya_core::agents::running::FgMatch;
            // 经 write_domain 一次性取回 (domain, writer, alive, fg_fd) 并立即释放 writer store 锁，
            // 避免后续记录滚动基线时在 SCROLLBACK_APPEND_LOCK 下触碰 writer store。
            let domain_handles = writers.write_domain(&tab_id);
            let shell_pid = domain_handles
                .as_ref()
                .and_then(|(_, _, _, fd)| fd.shell_pid())
                .map(|pid| pid as i32);
            let (agent_id, agent_pid, fg_unknown) =
                match kaya_core::agents::running::match_foreground_verbose_in_pty(
                    cfg!(windows),
                    pgid,
                    &ps_rows,
                    catalog,
                    shell_pid,
                ) {
                    FgMatch::Agent(a) => (Some(a.agent_id), Some(a.pid), None),
                    FgMatch::NoAgent => (None, None, None),
                    FgMatch::Unknown(u) => (None, None, Some(u)),
                };
            if let (
                Some(registry),
                Some(agent_id),
                Some(pid),
                Some(before),
                Some((_, _, alive, _)),
            ) = (
                registry,
                agent_id.as_deref(),
                agent_pid,
                before,
                domain_handles.as_ref(),
            ) {
                let generation = before.generation();
                if before.started_at != 0
                    && (cfg!(unix) || pid == before.pid)
                    && Arc::ptr_eq(alive, &source.grid_alive)
                    && catalog.supports_programmatic_input(agent_id)
                    && should_sample_observed_cwd(
                        registry,
                        &tab_id,
                        agent_id,
                        &generation,
                        source.cwd_revision,
                        cwd_tracker.as_deref(),
                        now,
                    )
                {
                    let identity = if pid == before.pid {
                        before
                    } else {
                        InstanceIdentity {
                            pid,
                            started_at: kaya_core::agents::instance::process_started_at(pid),
                        }
                    };
                    let cwd = kaya_core::agents::instance::process_cwd(identity);
                    #[cfg(unix)]
                    if cwd.is_some() {
                        cwd_checks.push((
                            tab_id.clone(),
                            agent_id.to_owned(),
                            identity,
                            pgid,
                            shell_pid,
                        ));
                    }
                    source.sampled_cwd = Some(cwd);
                    if let Some(tracker) = cwd_tracker.as_deref_mut() {
                        tracker.record(&tab_id, &generation, now);
                    }
                }
            }
            let after = kaya_core::agents::instance::foreground_instance(writers, &tab_id, catalog);
            #[cfg(feature = "isolated-test")]
            {
                source.negative_process_after =
                    after.map(|v| crate::verify_cold_negative::ProcessIdentity {
                        pid: v.pid,
                        started_at: v.started_at,
                    });
            }
            let instance_generation = if agent_id.is_some() && before == after {
                after
                    .filter(|identity| {
                        agent_id.as_deref() != Some(ANTIGRAVITY_CLI_ID)
                            || (Some(identity.pid) == agent_pid && identity.started_at != 0)
                    })
                    .map(|identity| identity.generation())
            } else {
                None
            };
            if source.grid_alive.load(std::sync::atomic::Ordering::SeqCst) {
                if let Some((domain, _, alive, fg_fd)) = domain_handles {
                    if Arc::ptr_eq(&alive, &source.grid_alive) {
                        source.owner_id = Some(domain.registration_id().to_owned());
                        source.fg_fd = Some(fg_fd);
                    }
                }
            }
            // 无 agent 也保留捕获前后均一致的真实 writer/grid 身份；
            // 原安全观察路径仍按既有条件清除 writer_epoch。
            #[cfg(feature = "isolated-test")]
            if agent_id.is_none()
                && fg_unknown.is_none()
                && source.grid_alive.load(std::sync::atomic::Ordering::SeqCst)
                && source.writer_epoch.is_some()
                && writers.observation_writer_epoch(&tab_id, &source.grid_alive)
                    == source.writer_epoch
            {
                source.negative_writer_epoch = source.writer_epoch.clone();
            }
            if source.writer_epoch.is_some()
                && (instance_generation.is_none()
                    || writers.observation_writer_epoch(&tab_id, &source.grid_alive)
                        != source.writer_epoch)
            {
                source.writer_epoch = None;
            }
            source.foreground_start_verified = instance_generation.is_some()
                && after.is_some_and(|identity| identity.started_at != 0);
            if instance_generation.is_none()
                || !source.grid_alive.load(std::sync::atomic::Ordering::SeqCst)
            {
                source.sampled_cwd = None;
            }
            captured.insert(tab_id.clone(), source);
            // 正文只由帧表达(Task 3 起不再有缓存尾部字段):legacy 尾部
            // 口径一律经 `frame.tail(OBSERVATION_TAIL_LINES)` 现场派生。
            // (`TAIL_LINES` 只是 #[cfg(test)] 的同一值别名,生产代码不得引用。)
            TabObservation::from_frame(tab_id, agent_id, frame, instance_generation, fg_unknown)
        })
        .collect();
    // 同 PID 的 exec 不改变启动时间。只在曾读到新目录的轮次共用一次
    // 复核快照，确认原前台进程仍是同一可协作 CLI，拒绝切换成 AGY 的目录。
    #[cfg(unix)]
    if !cwd_checks.is_empty() {
        use kaya_core::agents::running::{match_foreground_verbose_in_pty, FgMatch};
        let verified_rows = driving_roster::ps_snapshot();
        for (tab, agent, identity, pgid, shell_pid) in cwd_checks {
            let matches = matches!(
                match_foreground_verbose_in_pty(false, pgid, &verified_rows, catalog, shell_pid),
                FgMatch::Agent(current) if current.agent_id == agent && current.pid == identity.pid
            ) && kaya_core::agents::instance::process_started_at(identity.pid)
                == identity.started_at;
            if !matches {
                if let Some(source) = captured.get_mut(&tab) {
                    if source.sampled_cwd.is_some() {
                        source.sampled_cwd = Some(None);
                    }
                }
            }
        }
    }
    if let Some(tracker) = cwd_tracker {
        tracker.retain_active(&observations);
    }
    (observations, captured)
}

/// coding 模式(2026-08-17 修复):主动查询「此刻哪些 tab 正在等待用户决策」。
///
/// 事件流是转移触发的(None→Some 才发):coding 模式开启的瞬间、或前端
/// listener 就绪之前画面里已经挂着的审批菜单,永远不会再有新事件 ——
/// 用户看到的就是「开着 coding 模式却毫无感知」。前端在「模式打开 /
/// app 启动且模式持久化为开 / chat 回合收尾」时调本命令回填。
///
/// 实现:用一个全新的 InteractionWatcher 对当前观察 poll 一次 —— 空初始
/// 状态下所有命中 interaction_patterns 的 tab 都会迁移出 Waiting 事件,
/// 正好就是「当前等待清单」。幂等无状态,不动常驻 watcher 的指纹。
#[tauri::command]
pub async fn interaction_waiting_now(
    pty: tauri::State<'_, crate::pty_tauri::PtyState>,
    // 2026-10-08(P7):不再读用户 scrub_level —— 被动采集的屏幕内容不受
    // 用户档位降级,出口恒 Strict(与 llm_decide 画面摘要 guard 同口径,
    // 见 llm_commands.rs::guard_decide_state_text)。State 保留占位的
    // 原因是 wire 形状与测试 mock 不再变。
    _llm: tauri::State<'_, kaya_core::llm::state::LLMState>,
) -> Result<Vec<TuiInteractionPayload>, String> {
    // collect_observations 里有阻塞活(ps_snapshot() 子进程 + 逐 tab
    // 屏幕快照),不能直接跑在 async worker 上 —— 与
    // agents_model_config_get 同 pattern,整体搬进 spawn_blocking。
    // store 都是 Arc 封装,clone 出 State 后 move 进闭包。
    let history = pty.terminal_history.clone();
    let writers = pty.terminal_writers.clone();
    let (catalog, observations) = tauri::async_runtime::spawn_blocking(move || {
        let catalog = load_catalog();
        let observations = collect_observations(&history, &writers, &catalog);
        (catalog, observations)
    })
    .await
    .map_err(|e| format!("interaction_waiting_now join error: {e}"))?;
    let (mut watcher, _) = InteractionWatcher::new(&catalog);
    // P7:恒 Strict(见上方 _llm 参数注释)。
    let level = ScrubLevel::Strict;
    let payloads = watcher
        .poll(&observations)
        .into_iter()
        .filter_map(|evt| match evt {
            InteractionEvent::Waiting {
                tab_id,
                agent_id,
                excerpt,
            } => {
                let frame = observations
                    .iter()
                    .find(|o| o.tab_id == tab_id)
                    .map(|o| o.frame.clone());
                Some(TuiInteractionPayload {
                    kind: "waiting",
                    options: frame
                        .as_ref()
                        .map(|frame| watcher.menu_options(&agent_id, frame))
                        .unwrap_or_default()
                        .into_iter()
                        .map(|o| MenuOption {
                            key: o.key,
                            label: scrub_text(&o.label, level).text,
                        })
                        .collect(),
                    tab_id,
                    agent_id,
                    excerpt: scrub_text(&excerpt, level).text,
                    status: None,
                })
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let _ = kaya_core::app_log::io::append_line(
        "interaction_watch",
        "info",
        serde_json::json!({
            "event": "waiting_now",
            "observed_tabs": observations.len(),
            "waiting_tabs": payloads.iter().map(|p| p.tab_id.clone()).collect::<Vec<_>>(),
        }),
    )
    .await;
    Ok(payloads)
}

/// idle 回填通道(2026-08-21):主动查询「此刻哪些 tab 处于空闲(对方跑完了)」。
///
/// 与 interaction_waiting_now 互补:waiting_now 用全新 watcher 重放当前观察
/// 拿等待清单,而 idle 判定依赖连续多轮画面稳定性(单次重放不可重算),
/// 所以改由常驻 watcher loop 维护的 InteractionIdleStore 直接出清单。
/// 新鲜度 ≤ POLL_INTERVAL(2s)—— store 每轮随事件更新、随观察 prune;
/// excerpt 在返回前过 scrub(与 waiting_now 同一管道)。
/// 前端在 chat 回合收尾时随 waiting_now 一起拉取,按指纹去重后过既有判闸。
#[tauri::command]
pub async fn interaction_idle_now(
    idle: tauri::State<'_, InteractionIdleStore>,
    // P7:恒 Strict,不再读用户档位(见 interaction_waiting_now 注释)。
    _llm: tauri::State<'_, kaya_core::llm::state::LLMState>,
) -> Result<Vec<TuiInteractionPayload>, String> {
    let level = ScrubLevel::Strict;
    let entries: Vec<(String, IdleEntry)> = idle
        .lock()
        .map(|g| g.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    let payloads = entries
        .into_iter()
        .map(|(tab_id, e)| TuiInteractionPayload {
            kind: "idle",
            tab_id,
            agent_id: e.agent_id,
            excerpt: scrub_text(&e.excerpt, level).text,
            options: Vec::new(),
            status: None,
        })
        .collect::<Vec<_>>();
    let _ = kaya_core::app_log::io::append_line(
        "interaction_watch",
        "info",
        serde_json::json!({
            "event": "idle_now",
            "idle_tabs": payloads.iter().map(|p| p.tab_id.clone()).collect::<Vec<_>>(),
        }),
    )
    .await;
    Ok(payloads)
}

/// chat slash 命令(2026-08-18):`/agents` 列出的运行中协同 agent pane。
/// waiting 是瞬时标注(仅供卡片提示);写入闸在 agent_command 复验。
#[derive(serde::Serialize, Clone)]
pub struct AgentTarget {
    pub tab_id: String,
    pub agent_id: String,
    pub display_name: String,
    pub waiting: bool,
}

/// observations → `/agents` 绑定候选。工作台的只读实例仍由状态快照显示。
fn agent_targets(
    catalog: &Catalog,
    watcher: &InteractionWatcher,
    observations: &[TabObservation],
) -> Vec<AgentTarget> {
    observations
        .iter()
        .filter_map(|o| {
            let agent = o.agent_id.as_deref()?;
            let entry = catalog
                .agents
                .iter()
                .find(|entry| entry.id == agent && entry.supports_programmatic_input())?;
            Some(AgentTarget {
                tab_id: o.tab_id.clone(),
                waiting: watcher.is_waiting(agent, &o.frame),
                display_name: entry.display_name.clone(),
                agent_id: agent.to_string(),
            })
        })
        .collect()
}

/// `/agents` 数据源(2026-08-18):列出当前运行中的协同 agent pane。
/// 复用 collect_observations(与常驻 watcher 同链,判定一致);阻塞活
/// 整体 spawn_blocking(与 interaction_waiting_now 同 pattern)。
#[tauri::command]
pub async fn coding_targets(
    pty: tauri::State<'_, crate::pty_tauri::PtyState>,
) -> Result<Vec<AgentTarget>, String> {
    let history = pty.terminal_history.clone();
    let writers = pty.terminal_writers.clone();
    // 观测数一并返回(日志要 observed/targets 两个数,闭包外拿不到)。
    let (observations, targets) = tauri::async_runtime::spawn_blocking(move || {
        let catalog = load_catalog();
        let observations = collect_observations(&history, &writers, &catalog);
        let (watcher, _) = InteractionWatcher::new(&catalog);
        let targets = agent_targets(&catalog, &watcher, &observations);
        (observations, targets)
    })
    .await
    .map_err(|e| format!("coding_targets join error: {e}"))?;
    let _ = kaya_core::app_log::io::append_line(
        "interaction_watch",
        "info",
        serde_json::json!({
            "event": "coding_targets",
            "observed": observations.len(),
            "targets": targets.len(),
        }),
    )
    .await;
    Ok(targets)
}

/// 运行中 agent 状态栏(2026-09-14,spec §6.2):首屏权威快照。
/// v2.4.0(2026-09-23)起改为纯读 AgentStateRegistry:watcher 常驻 loop
/// 冷启动播种一次 + RegistrySink 随事件流实时写入,本命令不再每叫一次
/// 就 ps + 全屏渲染重采(重采路径保留在 agent_status_entries_blocking,
/// 供冷启动播种与远程 DesktopSnapshotSource 使用)。wire 形状
/// AgentStatusEntry 逐字段不变;Exited 不出现(与旧「不在观察中即不
/// 出现」语义一致),Busy → "running"。
#[derive(serde::Serialize, Clone, Debug)]
pub struct AgentStatusEntry {
    pub tab_id: String,
    pub agent_id: String,
    pub display_name: String,
    pub state: &'static str, // "waiting" | "idle" | "running"
    pub excerpt: String,
    pub options: Vec<MenuOption>,
    /// 状态栏解析结果(2026-09-20):模型 / thinking / 权限 / context;
    /// None 段不序列化(与事件 payload 同口径),前端按缺省跳过。
    /// None = 该 agent 无 status_patterns 或画面解析不到。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<AgentUiStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agy_status: Option<crate::pty_tauri::agy_status::AgyStatus>,
    #[serde(skip)]
    pub(crate) instance_generation: Option<String>,
}

/// observations + idle 清单 → 状态栏快照。纯函数便于单测。
/// waiting 的 excerpt/options 语义与 interaction_waiting_now 完全一致
/// (poll 一次全新 watcher 拿 Waiting 事件 + menu_options)。
fn agent_status_entries(
    catalog: &Catalog,
    watcher: &mut InteractionWatcher,
    observations: &[TabObservation],
    idle_map: &std::collections::HashMap<String, IdleEntry>,
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    level: ScrubLevel,
) -> Vec<AgentStatusEntry> {
    // 1) waiting 集合:poll 一次拿 Waiting 事件(excerpt 语义与事件流一致)
    let waiting: std::collections::HashMap<String, String> = watcher
        .poll(observations)
        .into_iter()
        .filter_map(|evt| match evt {
            InteractionEvent::Waiting {
                tab_id, excerpt, ..
            } => Some((tab_id, excerpt)),
            _ => None,
        })
        .collect();
    observations
        .iter()
        .filter_map(|o| {
            let agent = o.agent_id.as_deref()?;
            let display_name = catalog
                .agents
                .iter()
                .find(|a| a.id == agent)
                .map(|a| a.display_name.clone())
                .unwrap_or_else(|| agent.to_string());
            let (state, excerpt, options) = if agent == ANTIGRAVITY_CLI_ID {
                ("running", String::new(), Vec::new())
            } else if let Some(ex) = waiting.get(&o.tab_id) {
                (
                    "waiting",
                    scrub_text(ex, level).text,
                    watcher
                        .menu_options(agent, &o.frame)
                        .into_iter()
                        .map(|opt| MenuOption {
                            key: opt.key,
                            label: scrub_text(&opt.label, level).text,
                        })
                        .collect(),
                )
            } else if let Some(e) = idle_map.get(&o.tab_id) {
                ("idle", scrub_text(&e.excerpt, level).text, Vec::new())
            } else {
                // 2026-09-17:running 也带画面摘要(开工/正在做的事情概况),
                // 与 Busy 事件同口径(activity_excerpt),出栈前过 scrub。
                (
                    "running",
                    scrub_text(&watcher.activity_excerpt(agent, &o.frame), level).text,
                    Vec::new(),
                )
            };
            Some(AgentStatusEntry {
                tab_id: o.tab_id.clone(),
                agent_id: agent.to_string(),
                display_name,
                state,
                excerpt,
                options,
                agy_status: None,
                instance_generation: o.instance_generation.clone(),
                // 状态行(2026-09-20):与事件流同一解析入口,出口同样过
                // finalize_ui_status(scrub + 模型库绑定兜底)。
                // v2.3.5 review MAJOR-2:屏幕解析整体 None(如 claude-code
                // 默认模式无 ⏵⏵ 行)也要走 finalize —— 模型库绑定兜底在
                // finalize 里,不能被 parse 门挡住;补完仍全空才不带
                // status(wire 上 None 整键不序列化)。
                status: {
                    // 只读快照：只计算合并状态，绝不记录 / 刷新 coordination facts。
                    let finalized = compute_finalized_status(
                        agent,
                        &o.tab_id,
                        watcher.parse_ui_status(agent, &o.frame).unwrap_or_default(),
                        registry,
                        level,
                    );
                    (!finalized.ui.is_empty()).then_some(finalized.ui)
                },
            })
        })
        .collect()
}

/// agent_status_snapshot 的阻塞核心(2026-09-15 抽出,远程访问 1-D 的
/// snapshot 端口复用,remote_tauri.rs::DesktopSnapshotSource):含 ps 快照
/// 与逐 tab 屏幕渲染,调用方负责 spawn_blocking。
pub(crate) fn agent_status_entries_blocking(
    history: &TerminalHistoryStore,
    writers: &TerminalWriterStore,
    idle_map: &std::collections::HashMap<String, IdleEntry>,
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    level: ScrubLevel,
) -> Vec<AgentStatusEntry> {
    let catalog = load_catalog();
    let observations = collect_observations(history, writers, &catalog);
    let (mut watcher, _) = InteractionWatcher::new(&catalog);
    agent_status_entries(
        &catalog,
        &mut watcher,
        &observations,
        idle_map,
        registry,
        level,
    )
}

/// agent_status_snapshot 的注册表读路径(2026-09-23,v2.4.0):纯读
/// AgentStateRegistry,不再全量重采(ps + 逐 tab 渲染)。wire 形状
/// AgentStatusEntry 逐字段不变:Busy/Running → "running";Exited 不出现;
/// display_name 仍按 catalog 解析(与 agent_status_entries 内联逻辑同源)。
pub(crate) fn agent_status_entries_from_registry(
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
) -> Vec<AgentStatusEntry> {
    use kaya_core::agents::state_registry::{snapshot, AgentRunState};
    let catalog = load_catalog();
    snapshot(registry)
        .into_iter()
        .filter(|(_, e)| e.state != AgentRunState::Exited)
        .map(|(tab_id, e)| {
            let state = if e.agent_id == ANTIGRAVITY_CLI_ID {
                "running"
            } else {
                match e.state {
                    AgentRunState::Waiting => "waiting",
                    AgentRunState::Idle => "idle",
                    _ => "running",
                }
            };
            AgentStatusEntry {
                tab_id,
                display_name: catalog
                    .agents
                    .iter()
                    .find(|a| a.id == e.agent_id)
                    .map(|a| a.display_name.clone())
                    .unwrap_or_else(|| e.agent_id.clone()),
                agent_id: e.agent_id,
                state,
                excerpt: e.excerpt,
                options: e.options,
                status: e.ui_status,
                agy_status: None,
                instance_generation: None,
            }
        })
        .collect()
}

pub(crate) fn agent_status_snapshot_entries(
    state_registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    pty: &crate::pty_tauri::PtyState,
) -> Vec<AgentStatusEntry> {
    let mut entries = agent_status_entries_from_registry(state_registry);
    let mut agy_statuses = pty.agy_status_snapshot();
    for entry in &mut entries {
        if entry.agent_id == ANTIGRAVITY_CLI_ID {
            entry.agy_status = agy_statuses.remove(&entry.tab_id);
        }
    }
    entries
}

#[tauri::command]
pub async fn agent_status_snapshot(
    state_registry: tauri::State<'_, kaya_core::agents::state_registry::AgentStateRegistry>,
    pty: tauri::State<'_, crate::pty_tauri::PtyState>,
) -> Result<Vec<AgentStatusEntry>, String> {
    // v2.4.0(2026-09-23):纯读注册表,无 ps / 屏幕渲染,无需 spawn_blocking。
    let entries = agent_status_snapshot_entries(&state_registry, &pty);
    let _ = kaya_core::app_log::io::append_line(
        "interaction_watch",
        "info",
        serde_json::json!({
            "event": "agent_status_snapshot",
            "entries": entries.len(),
        }),
    )
    .await;
    Ok(entries)
}

pub(crate) fn publish_reconciled_agy_statuses<'a>(
    state_registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    reconciled: Vec<crate::pty_tauri::agy_status::AgyStatusEvent>,
    agy_confirmed: &[(&'a str, &'a str, &'a Arc<AtomicBool>)],
    now_ts: std::time::SystemTime,
    mut emit_agy: impl FnMut(crate::pty_tauri::agy_status::AgyStatusEvent),
) {
    let agy_candidates: std::collections::HashMap<&str, (&str, &Arc<AtomicBool>)> = agy_confirmed
        .iter()
        .map(|&(tab_id, gen, alive)| (tab_id, (gen, alive)))
        .collect();
    let mut updated_agy_tabs: Vec<String> = Vec::new();
    for status in reconciled {
        let tab_id = status.tab_id().to_owned();
        let sampled_cwd = agy_candidates
            .get(tab_id.as_str())
            .and_then(|(gen, alive)| sample_verified_agy_cwd(gen, Some(*alive)));
        sync_agy_registry_status(state_registry, &tab_id, status.state(), sampled_cwd, now_ts);
        updated_agy_tabs.push(tab_id);
        emit_agy(status);
    }
    for (tab_id, (gen, alive)) in agy_candidates {
        if updated_agy_tabs.iter().any(|t| t == tab_id) {
            continue;
        }
        let needs_cwd = kaya_core::agents::state_registry::entry_snapshot(state_registry, tab_id)
            .is_some_and(|e| e.agent_id == ANTIGRAVITY_CLI_ID && e.cwd.is_none());
        if needs_cwd {
            if let Some(sampled_cwd) = sample_verified_agy_cwd(gen, Some(alive)) {
                kaya_core::agents::state_registry::set_agy_cwd(
                    state_registry,
                    tab_id,
                    Some(sampled_cwd),
                );
            }
        }
    }
}

pub(crate) fn sync_agy_registry_status(
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    tab_id: &str,
    status: Option<kaya_core::pty::agy_status::AgyTurnStatus>,
    cwd: Option<String>,
    now: std::time::SystemTime,
) {
    kaya_core::agents::state_registry::set_agy_status(registry, tab_id, status, now);
    if let Some(cwd) = cwd {
        kaya_core::agents::state_registry::set_agy_cwd(registry, tab_id, Some(cwd));
    }
}

fn sample_verified_agy_cwd(
    generation: &str,
    grid_alive: Option<&Arc<AtomicBool>>,
) -> Option<String> {
    if !grid_alive.is_some_and(|alive| alive.load(std::sync::atomic::Ordering::SeqCst)) {
        return None;
    }
    let (pid_str, started_str) = generation.split_once(':')?;
    let pid: i32 = pid_str.parse().ok()?;
    let started_at: u64 = started_str.parse().ok()?;
    if pid <= 0 || started_at == 0 {
        return None;
    }
    kaya_core::agents::instance::process_cwd(kaya_core::agents::instance::InstanceIdentity {
        pid,
        started_at,
    })
}

/// 受限 peer 读前/读后身份采样，复用生产 watcher 的前台身份通道。
#[cfg(test)]
pub(crate) fn peer_observation(
    history: &TerminalHistoryStore,
    writers: &TerminalWriterStore,
    tab: &str,
) -> Option<TabObservation> {
    collect_observations(history, writers, &load_catalog())
        .into_iter()
        .find(|o| o.tab_id == tab)
}

/// interaction_answer 的复验 + 写入核心(2026-09-15 抽出)。
///
/// 远程访问 1-D 的 RemoteAgentControl 端口(remote_tauri.rs
/// WatcherAgentControl)复用同一份逻辑:写前复验(tab 存活、前台白名单
/// agent、菜单仍在画面、key 是合法选项)+ 原子写入,全部阻塞活 ——
/// 调用方负责 spawn_blocking;key 的 1-9 形状校验由调用方(命令 /
/// 远程分发层各自入口)先行完成。返回菜单 label(已过 scrub),
/// 远程端口丢弃它只取 Ok/Err。
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_interaction_answer(
    history: &TerminalHistoryStore,
    writers: &TerminalWriterStore,
    tab_id: &str,
    key: &str,
    level: ScrubLevel,
) -> Result<String, String> {
    run_interaction_answer_with_wait(history, writers, tab_id, key, level, WRITE_DOMAIN_WAIT)
}

/// 同 [`run_interaction_answer`],但写入域的等待期限可指定 —— 测试用
/// 极短期限,不必真等 5s。
fn run_interaction_answer_with_wait(
    history: &TerminalHistoryStore,
    writers: &TerminalWriterStore,
    tab_id: &str,
    key: &str,
    level: ScrubLevel,
    wait: std::time::Duration,
) -> Result<String, String> {
    run_interaction_answer_validated(
        history,
        writers,
        tab_id,
        key,
        level,
        wait,
        None,
        &load_catalog(),
    )
}

/// peer 用户回答的可选最终验证口；位于同一写域与 writer 锁内，不改变本机语义。
type InteractionAnswerValidator<'a> = dyn Fn(&TabObservation) -> Result<(), String> + 'a;

/// 围绕单次实际 PTY 写入（及紧邻提交动作）的作用域写栅栏。
/// 锁序不变量：`pane_domain -> writer.lock() -> write_fence（叶锁，例如 spa_shutdown）`；
/// 绝不在 `collect_observations`（`ps`）或 `SUBMIT_KEY_DELAY` 睡眠期间持有。
pub(crate) type WriteFence<'a> =
    &'a dyn Fn(&mut dyn FnMut() -> Result<(), String>) -> Result<(), String>;

fn run_with_write_fence(
    write_fence: Option<WriteFence<'_>>,
    mut op: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    if let Some(fence) = write_fence {
        fence(&mut op)
    } else {
        op()
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_interaction_answer_validated(
    history: &TerminalHistoryStore,
    writers: &TerminalWriterStore,
    tab_id: &str,
    key: &str,
    level: ScrubLevel,
    wait: std::time::Duration,
    validate: Option<&InteractionAnswerValidator<'_>>,
    catalog: &Catalog,
) -> Result<String, String> {
    run_interaction_answer_committed(
        history, writers, tab_id, key, level, wait, validate, None, catalog,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_interaction_answer_committed(
    history: &TerminalHistoryStore,
    writers: &TerminalWriterStore,
    tab_id: &str,
    key: &str,
    level: ScrubLevel,
    wait: std::time::Duration,
    pre_verify: Option<&InteractionAnswerValidator<'_>>,
    pre_write_commit: Option<&InteractionAnswerValidator<'_>>,
    catalog: &Catalog,
) -> Result<String, String> {
    run_interaction_answer_committed_with_fence(
        history,
        writers,
        tab_id,
        key,
        level,
        wait,
        pre_verify,
        pre_write_commit,
        None,
        catalog,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_interaction_answer_committed_with_fence(
    history: &TerminalHistoryStore,
    writers: &TerminalWriterStore,
    tab_id: &str,
    key: &str,
    level: ScrubLevel,
    wait: std::time::Duration,
    pre_verify: Option<&InteractionAnswerValidator<'_>>,
    pre_write_commit: Option<&InteractionAnswerValidator<'_>>,
    write_fence: Option<WriteFence<'_>>,
    catalog: &Catalog,
) -> Result<String, String> {
    let (watcher, _) = InteractionWatcher::new(catalog);
    // 2026-10-30(review I1):取 **per-pane 写入域** —— 交互卡片的菜单
    // 数字键与用户终端输入 / chat 转发 / 运行时配置 / LLM terminal_write
    // 走同一个域。此前本路径绕过了域:运行时配置正在 Claude `/model`
    // picker 里导航时点「waiting」卡片,那个数字键会被插进 picker 的
    // 输入行,随后的 session-only 提交可能落到**另一行**上(会话里真正
    // 被改掉的是 B 模型)。域把这类交叉写挡在门外。
    let Some((domain, writer, alive, fg_fd)) = writers.write_domain(tab_id) else {
        return Err(format!("unknown tab_id {tab_id:?}"));
    };
    if !alive.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("该 tab 的 PTY 已关闭".into());
    }
    // 有界租约(2026-10-30 review I2):域被占着(运行时配置整段 picker
    // 操作,预算上限 45s)时不无限等 —— 卡片点击报「正忙」比静默挂住
    // 一分钟更可解释,且绝不与在途写交叉。
    let _pane_guard = domain
        .acquire_until(std::time::Instant::now() + wait)
        .map_err(|_| WRITE_DOMAIN_BUSY.to_string())?;
    use std::io::Write;
    let mut w = writer.lock();
    // 锁内重验(2026-08-18 review,TOCTOU 收窄):校验与写入之间的窗口
    // 里画面可能已变化 —— 校验用的观察在拿锁之后重采,与写入原子化
    // (同一 writer 的并发写串行)。alive 也重读:tab 若在初次校验后
    // 关闭,这里读到 false 直接拒写,不落键到半死的管道。
    // 注意:锁范围因此覆盖 collect_observations(含 ps_snapshot 子进程,
    // ~10-50ms)—— 这是拿「同 tab 并发写阻塞一拍」换「校验与写入原子」,
    // 有意为之(用户点击频率极低,其他 tab 不受影响);validation 挪出
    // 锁外就回到本修复要关的 TOCTOU。
    if !alive.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("该 tab 的 PTY 已关闭".into());
    }
    let observations = collect_observations(history, writers, catalog);
    let obs = observations
        .iter()
        .find(|o| o.tab_id == tab_id)
        .ok_or_else(|| "该 tab 当前无可用画面".to_string())?;
    let Some(agent) = obs.agent_id.as_deref() else {
        return Err("该 tab 前台不是受支持的 AI CLI".into());
    };
    if !catalog.supports_programmatic_input(agent) {
        return Err(AGENT_INPUT_UNSUPPORTED.into());
    }
    let generation = obs
        .instance_generation
        .as_deref()
        .ok_or_else(|| "该 tab 当前没有可确认的前台实例".to_owned())?;
    if !watcher.is_waiting(agent, &obs.frame) {
        return Err("确认菜单已不在画面中(可能已被处理)".into());
    }
    let options = watcher.menu_options(agent, &obs.frame);
    let Some(opt) = options.iter().find(|o| o.key == key) else {
        return Err(format!("选项 {key} 不在当前菜单中"));
    };
    if let Some(verify) = pre_verify {
        verify(obs)?;
    }
    let continuation = writers.automatic_continuation_check(tab_id, generation, &domain, agent)?;
    if continuation
        .as_ref()
        .is_some_and(|check| !check.is_current())
    {
        return Err(kaya_core::agents::observation::AUTOMATIC_CONTINUATION_PAUSED.into());
    }
    if !matches!(
        kaya_core::agents::running::foreground_agent_outcome(&fg_fd, catalog),
        kaya_core::agents::running::DetectOutcome::Agent(current) if current.agent_id == agent
    ) || kaya_core::agents::instance::input_instance_for_fd(&fg_fd, catalog)
        .is_none_or(|identity| identity.generation() != generation)
    {
        return Err("该 tab 前台 agent 已变化,应答已中止".into());
    }
    if !writers.matches_current_writer(tab_id, &domain, &writer) {
        return Err("该 tab 的 PTY 已关闭".into());
    }
    // 全部写前门禁与前台身份复核通过后，在 write_fence 作用域锁内紧邻 write_all 原子消费/退休
    // waiting ticket 并写出按键，与 SPA 撤销严格互斥（#10a / P1-9）。
    run_with_write_fence(write_fence, || {
        if let Some(commit) = pre_write_commit {
            commit(obs)?;
        } else {
            kaya_core::remote::peer_agent_access::waiting_tickets()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retire_for_input(tab_id, obs.instance_generation.as_deref());
        }
        w.write_all(key.as_bytes())
            .and_then(|()| w.flush())
            .map_err(|e| format!("write failed: {e}"))
    })?;
    Ok(scrub_text(&opt.label, level).text)
}

/// 交互卡片的选项点击(2026-08-17):把用户选择的菜单数字键写回 TUI。
///
/// 设计原则:coding 模式下用户必须能在 chat 里完成 TUI 中的一切操作
/// (远程 channel 场景没有 tab 可聚焦);LLM 不擅自代办,但用户本人
/// 的决策不能被迫离开 chat。
///
/// 边界(与 terminal_write 的驾驶授权正交,本命令不旁路它):
/// - key 只允许菜单个位数字(1-9)——不是任意字节写入通道;
/// - 写前复验:tab 存活、前台仍是白名单协同 agent、确认菜单仍在画面
///   中(等待未解除)、key 是当前菜单的合法选项 —— 四道全过才写,
///   任一不满足即拒(fail closed);卡片过期/菜单已处理时点击安全报错。
/// - 点击是用户本人的显式动作(与在终端按键同级),不要求 LLM 驾驶授权。
#[tauri::command]
pub async fn interaction_answer(
    pty: tauri::State<'_, crate::pty_tauri::PtyState>,
    // P7:恒 Strict,不再读用户档位(见 interaction_waiting_now 注释)。
    _llm: tauri::State<'_, kaya_core::llm::state::LLMState>,
    tab_id: String,
    key: String,
) -> Result<String, String> {
    if key.len() != 1
        || !key
            .bytes()
            .next()
            .is_some_and(|b| (b'1'..=b'9').contains(&b))
    {
        return Err("invalid key: only menu digits 1-9 allowed".into());
    }
    let history = pty.terminal_history.clone();
    let writers = pty.terminal_writers.clone();
    // 返回给前端当 answer_label 的菜单 label 与 excerpt 同走 scrub(恒
    // Strict,P7)。
    let level = ScrubLevel::Strict;
    let tab_id_log = tab_id.clone();
    let key_log = key.clone();
    // collect_observations / ps / 写入都是阻塞活,整体搬进 spawn_blocking
    // (与 interaction_waiting_now 同 pattern)。
    let label = tauri::async_runtime::spawn_blocking(move || {
        run_interaction_answer(&history, &writers, &tab_id, &key, level)
    })
    .await
    .map_err(|e| format!("interaction_answer join error: {e}"))??;
    let _ = kaya_core::app_log::io::append_line(
        "interaction_watch",
        "info",
        serde_json::json!({ "event": "answer", "tab_id": tab_id_log, "key": key_log, "label": label }),
    )
    .await;
    Ok(label)
}

/// agent_command 的核心(单测入口):复验 + 写入,不含 Tauri State。
/// 安全模式镜像 interaction_answer(§6.2):writer 锁内重采观察复验
/// (pane 存活 / 前台白名单协同 agent / **绑定 agentId 身份比对** /
/// 非等待菜单)→ 原子写入 text + 延时 \r(校验与写入原子化,同 tab
/// 并发写串行;\r 单独发是 paste-burst 规避,见 write_command 注释)。
///
/// 锁内跑 collect_observations(含 ps 子进程 ~10-50ms)换「校验与写入
/// 原子」,同 tab 并发写阻塞一拍,有意为之(对齐 interaction_answer
/// 274-277 行的注释)。expected_agent 是绑定快照的 agentId,比对失败
/// 说明同 pane 前台已切到别的 agent —— fail-closed 拒写(§6.2)。
///
/// 身份比对分支在单测中不可达(需真实 ps 前台识别出 Some(agent)),
/// 与成功路径同属「依赖真实 ps 前台识别,由前端契约测试 + 冒烟覆盖」。
///
/// pub(crate)(2026-09-15,远程访问 1-D):remote_tauri.rs 的
/// RemoteAgentControl 端口(WatcherAgentControl)复用同一份复验 + 写入。
pub(crate) fn run_agent_command(
    history: &TerminalHistoryStore,
    writers: &TerminalWriterStore,
    tab_id: &str,
    text: &str,
    expected_agent: &str,
) -> Result<(), String> {
    run_agent_command_validated(history, writers, tab_id, text, expected_agent, None, None)
}

pub(crate) fn run_agent_command_validated(
    history: &TerminalHistoryStore,
    writers: &TerminalWriterStore,
    tab_id: &str,
    text: &str,
    expected_agent: &str,
    expected_generation: Option<&str>,
    validate: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<(), String> {
    run_agent_command_validated_with_fence(
        history,
        writers,
        tab_id,
        text,
        expected_agent,
        expected_generation,
        validate,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_agent_command_validated_with_fence(
    history: &TerminalHistoryStore,
    writers: &TerminalWriterStore,
    tab_id: &str,
    text: &str,
    expected_agent: &str,
    expected_generation: Option<&str>,
    validate: Option<&dyn Fn() -> Result<(), String>>,
    final_check: Option<&dyn Fn() -> Result<(), String>>,
    write_fence: Option<WriteFence<'_>>,
) -> Result<(), String> {
    let catalog = load_catalog();
    run_agent_command_with_observer_write_fenced(
        writers,
        tab_id,
        text,
        expected_agent,
        expected_generation,
        validate,
        &|| collect_observations(history, writers, &catalog),
        final_check,
        write_fence,
        &catalog,
    )
}

#[cfg(test)]
fn run_agent_command_with_observer(
    writers: &TerminalWriterStore,
    tab_id: &str,
    text: &str,
    expected_agent: &str,
    expected_generation: Option<&str>,
    validate: Option<&dyn Fn() -> Result<(), String>>,
    observe: &dyn Fn() -> Vec<TabObservation>,
) -> Result<(), String> {
    run_agent_command_with_observer_write_fenced(
        writers,
        tab_id,
        text,
        expected_agent,
        expected_generation,
        validate,
        observe,
        None,
        None,
        &load_catalog(),
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn run_agent_command_with_observer_fenced(
    writers: &TerminalWriterStore,
    tab_id: &str,
    text: &str,
    expected_agent: &str,
    expected_generation: Option<&str>,
    validate: Option<&dyn Fn() -> Result<(), String>>,
    observe: &dyn Fn() -> Vec<TabObservation>,
    final_check: Option<&dyn Fn() -> Result<(), String>>,
    catalog: &Catalog,
) -> Result<(), String> {
    run_agent_command_with_observer_write_fenced(
        writers,
        tab_id,
        text,
        expected_agent,
        expected_generation,
        validate,
        observe,
        final_check,
        None,
        catalog,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_agent_command_with_observer_write_fenced(
    writers: &TerminalWriterStore,
    tab_id: &str,
    text: &str,
    expected_agent: &str,
    expected_generation: Option<&str>,
    validate: Option<&dyn Fn() -> Result<(), String>>,
    observe: &dyn Fn() -> Vec<TabObservation>,
    final_check: Option<&dyn Fn() -> Result<(), String>>,
    write_fence: Option<WriteFence<'_>>,
    catalog: &Catalog,
) -> Result<(), String> {
    if let Some(validate) = validate {
        validate()?;
    }
    let (watcher, _) = InteractionWatcher::new(catalog);
    // 2026-10-30(Task 4 fix round 1):取 **per-pane 写入域** —— chat 转发
    // 与用户终端输入 / 运行时配置 / LLM terminal_write 走同一个域,字节
    // 不交叉(运行时配置的 picker 导航与提交之间不会被插进半截命令)。
    let Some((domain, writer, alive, _fd)) = writers.write_domain(tab_id) else {
        return Err(format!("unknown tab_id {tab_id:?}"));
    };
    if !alive.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("该 tab 的 PTY 已关闭".into());
    }
    // 独占租约:运行时配置整段 picker 操作期间,本命令排队等待
    // (不报错、不交叉写)。
    // 2026-10-30(review I2):改为**有界**等待 —— 无期限 acquire 会把
    // 「别的写路径在途」变成「界面卡住」(运行时配置预算上限 45s)。
    let _pane_guard = domain
        .acquire_until(std::time::Instant::now() + WRITE_DOMAIN_WAIT)
        .map_err(|_| WRITE_DOMAIN_BUSY.to_string())?;
    if let Some(validate) = validate {
        validate()?;
    }
    let mut w = writer.lock();
    if let Some(validate) = validate {
        validate()?;
    }
    // alive 复读:tab 若在初次校验后关闭,这里读到 false 直接拒写。
    if !alive.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("该 tab 的 PTY 已关闭".into());
    }
    let observations = observe();
    let obs = observations
        .iter()
        .find(|o| o.tab_id == tab_id)
        .ok_or_else(|| "该 tab 当前无可用画面".to_string())?;
    let Some(agent) = obs.agent_id.as_deref() else {
        return Err("该 tab 前台不是受支持的 AI CLI".into());
    };
    if !catalog.supports_programmatic_input(agent) {
        return Err(AGENT_INPUT_UNSUPPORTED.into());
    }
    // Round2 I-1:身份比对 —— 绑定的是「某个 agent pane」,同 pane 前台
    // 切到别的 agent 后转发必须拒(fail-closed 链唯一真实口子:仅靠
    // 「前台是白名单 agent」拦不住 kimi→claude 切换后的错发)。
    let generation = obs
        .instance_generation
        .as_deref()
        .ok_or_else(|| "该 tab 当前没有可确认的前台实例".to_owned())?;
    if expected_generation.is_some_and(|g| generation != g) {
        return Err("peer_agent_stale".into());
    }
    if agent != expected_agent {
        return Err(format!("该 tab 前台已切换为 {agent},请重新 /agents 绑定"));
    }
    if watcher.is_waiting(agent, &obs.frame) {
        return Err("该 agent 正在等待决策菜单,先应答当前菜单再发命令".into());
    }
    if watcher.waiting_region_unknown(agent, &obs.frame) {
        return Err("该 agent 的等待区域无法确认,先应答当前菜单或刷新后再发命令".into());
    }
    // R4 复核修复(M7 同款):SUBMIT_KEY_DELAY 窗口内 agent 退出 / 前台
    // 切换 / PTY 关闭,\r 会落进普通 shell 把用户输入的 /xxx 文本当命令
    // 执行 —— \r 发出前按同一标准(存活 + 前台仍是绑定 agent)复验一次,
    // fail closed 丢弃提交键。威胁低于 LLM 路径(文本是用户本人敲的),
    // 但命令一样会被执行。
    let continuation = writers.automatic_continuation_check(tab_id, generation, &domain, agent)?;
    let recheck = || -> Result<(), String> {
        if let Some(validate) = validate {
            validate()?;
        }
        if !alive.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("该 tab 的 PTY 已关闭".into());
        }
        let observations = observe();
        let obs = observations
            .iter()
            .find(|o| o.tab_id == tab_id)
            .ok_or_else(|| "该 tab 当前无可用画面".to_string())?;
        if expected_generation.is_some() && obs.instance_generation.as_deref() != Some(generation) {
            return Err("peer_agent_stale".into());
        }
        if obs.agent_id.as_deref() != Some(agent)
            || obs.instance_generation.as_deref() != Some(generation)
        {
            return Err("该 tab 前台 agent 已变化,提交已中止".to_string());
        }
        Ok(())
    };
    // 机器派发正文若已写出而提交被拒，必须隔离排队输入，避免用户 Enter
    // 代为提交残留正文。用户本机 slash 保留原有显式输入语义。
    struct PartialPeerInput {
        domain: Arc<kaya_core::pty::pane_writer::PaneWriteDomain>,
        armed: bool,
    }
    impl Drop for PartialPeerInput {
        fn drop(&mut self) {
            if self.armed {
                self.domain.quarantine_user_input();
            }
        }
    }
    let mut partial = PartialPeerInput {
        domain: domain.clone(),
        armed: false,
    };
    let before_write = || -> Result<(), String> {
        if !writers.matches_current_writer(tab_id, &domain, &writer) {
            return Err("该 tab 的 PTY 已关闭".into());
        }
        if !writers.verify_observation_binding(tab_id, generation, &domain, agent) {
            return Err(kaya_core::agents::observation::AUTOMATIC_CONTINUATION_PAUSED.into());
        }
        if let Some(check) = final_check {
            // 持同一个 pane 域 / writer，末端只 try-lock 撤票；竞争不等待，
            // 回执失效不撤票、不激活输入尝试，也不开始任何 OS write。
            {
                let mut tickets = kaya_core::remote::peer_agent_access::waiting_tickets()
                    .try_lock()
                    .map_err(|_| "execution_denied".to_owned())?;
                check()?;
                tickets.retire_for_input(tab_id, None);
            }
            check()?;
        }
        if continuation
            .as_ref()
            .is_some_and(|check| !check.is_current())
        {
            return Err(kaya_core::agents::observation::AUTOMATIC_CONTINUATION_PAUSED.into());
        }
        partial.armed = true;
        Ok(())
    };
    write_command_fenced(&mut *w, text, recheck, before_write, write_fence).map_err(|e| {
        let message = e.to_string();
        if message == "execution_denied" {
            message
        } else {
            format!("write failed: {message}")
        }
    })?;
    partial.armed = false;
    Ok(())
}

/// chat slash 命令转发(2026-08-18):把 `/xxx` 原文写入目标 agent 的
/// 输入行并回车执行(等价用户在终端手敲)。
///
/// 写入是用户本人的显式动作,与在终端按键同级,不要求 LLM 驾驶授权、
/// 不构成 terminal_write 旁路。隐私:app_log 只记元数据,不落命令
/// 原文(参数可能带敏感值)。agent_id 是前端绑定快照里的 agentId,
/// 供身份比对(该 tab 前台仍是绑定的那个 agent 才写)。
#[tauri::command]
pub async fn agent_command(
    pty: tauri::State<'_, crate::pty_tauri::PtyState>,
    tab_id: String,
    text: String,
    agent_id: String,
) -> Result<(), String> {
    validate_agent_command_text(&text)?;
    let history = pty.terminal_history.clone();
    let writers = pty.terminal_writers.clone();
    let tab_id_log = tab_id.clone();
    let len_log = text.len();
    // collect_observations 含阻塞活(ps 子进程),整体 spawn_blocking
    // (与 interaction_waiting_now 同 pattern);text 进闭包,日志只留 len。
    tauri::async_runtime::spawn_blocking(move || {
        run_agent_command(&history, &writers, &tab_id, &text, &agent_id)
    })
    .await
    .map_err(|e| format!("agent_command join error: {e}"))??;
    let _ = kaya_core::app_log::io::append_line(
        "interaction_watch",
        "info",
        serde_json::json!({ "event": "agent_command", "tab_id": tab_id_log, "len": len_log }),
    )
    .await;
    Ok(())
}

/// Tauri emit sink(任务 0-D):`tui:interaction` 事件的 WebView 出口。
/// 语义与原 `app.emit` 逐字一致:emit 失败(前端未挂载)静默丢弃,
/// 状态机下次迁移会重发。(泛型 Runtime:测试走 MockRuntime。)
struct TauriEmitSink<R: tauri::Runtime> {
    app: AppHandle<R>,
}

impl<R: tauri::Runtime> AgentStatusSink for TauriEmitSink<R> {
    fn emit(&self, payload: &TuiInteractionPayload) {
        #[cfg(feature = "isolated-test")]
        if payload.kind == "idle" {
            kaya_core::g2_safety_audit::record_tui_idle_emit(&payload.tab_id);
        }
        let _ = self.app.emit("tui:interaction", payload.clone());
    }
}

/// 可动态注册的 watcher 事件 sink 表(2026-09-15,远程访问 1-D)。
///
/// watcher 常驻轮询循环的 `FanoutAgentStatusSink` 在 boot 时一次成型,
/// 而远程 sink(remote/agent_sink.rs 的 RemoteAgentSink)随 remote
/// enable/disable 增删 —— 本表作为 fanout 里的一个**固定槽位**(它本身
/// 实现 AgentStatusSink),内部维护一张命名 sink 表:enable 时
/// `register("remote", …)`,disable 时按**实例身份**摘除
/// (`unregister_sink`),轮询循环零改动。命名注册:同名 register 直接
/// 替换(隐式 restart 幂等),摘除不存在静默(fail-safe,与 disable
/// 永远放行同语义)。
///
/// 为什么摘除按身份而不是按名(2026-09-15 review C1):enable-while-running
/// 的顺序是「先注册新实例 → 后 stop 旧实例」,旧实例的 stop 若按名摘除
/// 会把**新** sink 一起摘掉(remote 重启用后 agent_event 帧静默断流)。
///
/// 锁用 parking_lot(无毒化 —— emit 在 watcher 2s tick 热路径上,
/// poison panic 会连带炸掉常驻循环);emit 只拿读锁,注册/摘除极少。
#[derive(Default)]
pub struct AgentStatusSinkRegistry {
    sinks: parking_lot::RwLock<Vec<(String, Arc<dyn AgentStatusSink>)>>,
}

impl AgentStatusSinkRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册(或同名替换)一个 sink。
    pub fn register(&self, name: &str, sink: Arc<dyn AgentStatusSink>) {
        let mut sinks = self.sinks.write();
        if let Some(slot) = sinks.iter_mut().find(|(n, _)| n == name) {
            slot.1 = sink;
        } else {
            sinks.push((name.to_string(), sink));
        }
    }

    /// 摘除一个 sink(按**实例身份**:只摘同一个 Arc 指向的 sink;同名
    /// 但已换新的注册不受影响)。不存在则静默(disable 幂等)。
    ///
    /// 刻意不提供按名摘除(2026-09-15 review C1):enable-while-running
    /// 的顺序是「先注册新实例 → 后 stop 旧实例」,旧实例的 stop 若按名
    /// 摘除会把**新** sink 一起摘掉(remote 重启用后 agent_event 帧
    /// 静默断流)。
    pub fn unregister_sink(&self, sink: &Arc<dyn AgentStatusSink>) {
        self.sinks.write().retain(|(_, s)| !Arc::ptr_eq(s, sink));
    }

    /// 当前注册的 sink 数(测试断言用 —— 生产路径不读,
    /// cfg(test) 防 dead_code)。
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.sinks.read().len()
    }

    pub fn emit_to(&self, name: &str, payload: &TuiInteractionPayload) {
        let sinks: Vec<Arc<dyn AgentStatusSink>> = self
            .sinks
            .read()
            .iter()
            .filter(|(registered, _)| registered == name)
            .map(|(_, sink)| sink.clone())
            .collect();
        for sink in sinks {
            sink.emit(payload);
        }
    }
}

impl AgentStatusSink for AgentStatusSinkRegistry {
    fn emit(&self, payload: &TuiInteractionPayload) {
        // 快照后放锁再投递:某个 sink 的实现若回调用本表(理论上不应
        // 发生),读锁嵌套在 parking_lot 下会死锁;快照语义对本场景
        // 足够(注册表变更最多晚一轮事件生效)。
        let sinks: Vec<Arc<dyn AgentStatusSink>> =
            self.sinks.read().iter().map(|(_, s)| s.clone()).collect();
        for sink in sinks {
            sink.emit(payload);
        }
    }

    fn on_observations(&self, observations: &[TabObservation], watcher: &InteractionWatcher) {
        let sinks: Vec<Arc<dyn AgentStatusSink>> =
            self.sinks.read().iter().map(|(_, s)| s.clone()).collect();
        for sink in sinks {
            sink.on_observations(observations, watcher);
        }
    }

    fn on_polled_observations(
        &self,
        observations: &[TabObservation],
        watcher: &InteractionWatcher,
    ) {
        let sinks: Vec<Arc<dyn AgentStatusSink>> = self
            .sinks
            .read()
            .iter()
            .map(|(_, sink)| sink.clone())
            .collect();
        for sink in sinks {
            sink.on_polled_observations(observations, watcher);
        }
    }

    fn on_tabs_exited(&self, tabs: &[(String, String)]) {
        // 与 emit 同样的「快照后放锁再投递」纪律(2026-10-18)。
        let sinks: Vec<Arc<dyn AgentStatusSink>> =
            self.sinks.read().iter().map(|(_, s)| s.clone()).collect();
        for sink in sinks {
            sink.on_tabs_exited(tabs);
        }
    }
}

/// IM 主动通知 sink(任务 0-D):原 ChannelState::notify_interaction 挂钩
/// 的 sink 化。notify_interaction 是 async(开关/过滤/冷却/注入闸判定),
/// 而 sink 纪律是同步非阻塞 —— 这里经 unbounded 队列转交,专用 task 按
/// 到达顺序逐条 await:通知顺序与串行性与旧实现(事件循环内直接 await)
/// 完全一致,且 notify 的 await 不再占 watcher 2s 轮询节奏(旧注释已述
/// 其内部均为短临界区,此改动可观察行为不变)。
/// try_state 拿不到 ChannelState(mock 环境)时静默丢弃,与旧实现同款边界。
struct ImNotifySink {
    tx: tokio::sync::mpsc::UnboundedSender<crate::channel_tauri::TuiInteractionPayloadView>,
}

impl ImNotifySink {
    fn new<R: tauri::Runtime>(app: &AppHandle<R>) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<
            crate::channel_tauri::TuiInteractionPayloadView,
        >();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            while let Some(view) = rx.recv().await {
                if let Some(channel) = app.try_state::<crate::channel_tauri::ChannelState>() {
                    channel.notify_interaction(&view).await;
                }
            }
        });
        Self { tx }
    }
}

impl AgentStatusSink for ImNotifySink {
    fn emit(&self, payload: &TuiInteractionPayload) {
        // 通知 kind 映射:waiting=等输入 / idle=空闲完成 /
        // agent_appeared=前台 agent 上线 / agent_exited=agent 退出;
        // busy / resolved 不通知(channel 侧自行过滤)。
        let view = crate::channel_tauri::TuiInteractionPayloadView {
            kind: payload.kind.to_string(),
            tab_id: payload.tab_id.clone(),
            agent_id: payload.agent_id.clone(),
            excerpt: payload.excerpt.clone(),
        };
        // 接收端已关闭(app 退出中)时静默丢弃 —— 与旧「emit/notify 失败
        // 静默」同款边界。
        let _ = self.tx.send(view);
    }
}

/// 模型库变更自愈(2026-09-24,发版评审 I-1;纯函数核心,单测入口):
/// watcher 主循环的 mtime 哨兵命中时调用 —— v2.4.0 起快照纯读注册表,
/// 注册表里的 ui_status 是事件发出那一刻 finalize 的(模型段可能来自
/// 当时的绑定兜底),「重新绑定后前端重拉快照即刷新」的前提已不存在;
/// 这里对「模型段来自兜底」的条目按新库值重新 finalize,值变了才重发
/// status_update(复用 watcher 事件路径「值不变不发」语义),桌面快照 /
/// 侧栏 / agent_state / 远程全链路随事件流自愈。
///
/// 底座选取:当前屏幕解析值优先,解析落空(Some→None 语义)用 watcher
/// 保留值 —— 保留值里的屏幕段(thinking/permission/context)不能被仅含
/// 新模型的兜底状态覆盖。底座自带模型段的条目与绑定无关,跳过。
/// 清并重建 fallback_only_reported 去重标记:既有 fallback 补发块同轮
/// 不再重复发。新兜底为空(解绑 / 删条目)时重发空 status 做清零,
/// 注册表落盘侧规整为 None(见 state_registry::apply_payload)。
fn heal_fallback_statuses_on_library_change(
    watcher: &InteractionWatcher,
    observations: &[TabObservation],
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    fallback_only_reported: &mut std::collections::HashSet<(String, String)>,
    level: ScrubLevel,
) -> Vec<TuiInteractionPayload> {
    fallback_only_reported.clear();
    let current: std::collections::HashMap<String, Option<AgentUiStatus>> = {
        let map = registry.lock();
        map.iter()
            .map(|(k, e)| (k.clone(), e.ui_status.clone()))
            .collect()
    };
    let mut out = Vec::new();
    for obs in observations {
        let Some(agent) = &obs.agent_id else { continue };
        let parsed = watcher.parse_ui_status(agent, &obs.frame);
        let base_fresh = parsed.is_some();
        let base = parsed
            .or_else(|| watcher.retained_status(&obs.tab_id).cloned())
            .unwrap_or_default();
        // 屏幕 / 保留值自带模型段(kimi-code footer 等):模型与绑定无关,
        // 正常事件路径在管,不重发。
        if base.model.is_some() {
            continue;
        }
        // 覆盖即标记:既有 fallback 补发块同轮不再重复发。
        fallback_only_reported.insert((obs.tab_id.clone(), agent.clone()));
        let mut finalized = compute_finalized_status(agent, &obs.tab_id, base, registry, level);
        if !base_fresh {
            // Task 4(2026-11-23 spec §9):watcher 保留的 last_status 只是
            // **陈旧显示事实** —— 当前帧解析落空时它不得借自愈路径把
            // actual_* 屏幕事实的观察时间刷新成「刚观察到」(陈旧显示值
            // 变新鲜证据)。actual_* 原样保留**同一次快照**的既有事实
            // (由投影按 stale_after 标 Stale),只有 expected_model(新绑定
            // 声明)更新;不得二次加锁重读(见 FinalizedStatus 注释)。
            finalized.facts.actual_model = finalized.existing_facts.actual_model.clone();
            finalized.facts.actual_thinking = finalized.existing_facts.actual_thinking.clone();
            finalized.facts.actual_permission = finalized.existing_facts.actual_permission.clone();
            finalized.facts.actual_context_pct = finalized.existing_facts.actual_context_pct;
            finalized.facts.actual_context_detail =
                finalized.existing_facts.actual_context_detail.clone();
        }
        let next = (!finalized.ui.is_empty()).then_some(finalized.ui);
        if current.get(&obs.tab_id).cloned().flatten() == next {
            continue; // 值不变不重发
        }
        // 只有真的会发事件（= 状态真的变化）才记录事实，避免读路径刷新时间。
        record_finalized_facts(registry, &obs.tab_id, agent, finalized.facts);
        out.push(TuiInteractionPayload {
            kind: "status_update",
            // 新兜底为空也要发:空 status = 清零语义(卡片隐藏状态行)。
            status: Some(next.unwrap_or_default()),
            tab_id: obs.tab_id.clone(),
            agent_id: agent.clone(),
            excerpt: String::new(),
            options: Vec::new(),
        });
    }
    out
}

// 先关 source 票再逐条等待日志；不新建任务，保持同轮日志顺序。
async fn finish_source_then_flush_logs<T, F, Fut>(
    finish_source: impl FnOnce(),
    logs: Vec<T>,
    mut append: F,
) where
    F: FnMut(T) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    finish_source();
    for record in logs {
        append(record).await;
    }
}

/// 状态栏解析命中待生效确认 → 发 `AgentConfigOptimizeConfirmed` 事件。
///
/// 2026-10-21(通用 Agent 配置优化 Phase 2)。emit 失败静默(前端未挂载
/// 时下一轮状态变化会再触发;确认登记是幂等消费,不会重复确认)。
fn emit_pending_confirmations<R: tauri::Runtime>(
    app: &AppHandle<R>,
    agent_id: &str,
    status: &AgentUiStatus,
) {
    let hits = kaya_core::llm::config_optimize::match_status(agent_id, status);
    for (proposal_id, conversation_id, dimensions) in hits {
        let event = kaya_core::llm::events::LlmEvent::AgentConfigOptimizeConfirmed {
            conversation_id,
            proposal_id: proposal_id.clone(),
            agent_id: agent_id.to_string(),
            dimensions,
            ts: chrono::Local::now().timestamp_millis(),
        };
        let _ = app.emit("llm", &event);
    }
}

// 首帧仅在原 PTY 的 history/grid 与 writer 仍当前时尝试注册。
// grid 在同一 TerminalHistoryEntry 的生命周期内常驻，不由本函数重建。
fn first_capture_still_current(
    history: &TerminalHistoryStore,
    writers: &TerminalWriterStore,
    catalog: &Catalog,
    observation: &TabObservation,
    source: &CapturedSafetyObservation,
) -> bool {
    let Some(writer) = source.writer_epoch.as_deref() else {
        return false;
    };
    let Some(generation) = observation.instance_generation.as_deref() else {
        return false;
    };
    let Some(entry) = kaya_core::pty::history::get_history_entry(history, &observation.tab_id)
    else {
        return false;
    };
    let Ok(entry) = entry.lock() else {
        return false;
    };
    let history_current = Arc::ptr_eq(&entry.alive, &source.grid_alive)
        && entry.live_grid_handle().is_some()
        && source.grid_alive.load(std::sync::atomic::Ordering::SeqCst);
    drop(entry);
    if !history_current
        || writers
            .observation_writer_epoch(&observation.tab_id, &source.grid_alive)
            .as_deref()
            != Some(writer)
    {
        return false;
    }
    let foreground_current =
        kaya_core::agents::instance::foreground_instance(writers, &observation.tab_id, catalog)
            .is_some_and(|id| id.started_at != 0 && id.generation() == generation);
    foreground_current
        && source.grid_alive.load(std::sync::atomic::Ordering::SeqCst)
        && writers
            .observation_writer_epoch(&observation.tab_id, &source.grid_alive)
            .as_deref()
            == Some(writer)
}

// 每一原生轮次都对账，包括前台未知/确认无Agent；不能沿用上轮clean强身份。
fn reconcile_coordination_observation(
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    observation: &TabObservation,
    captured_at: Option<std::time::Instant>,
    frame_fingerprint: Option<String>,
    capture: Option<&CapturedSafetyObservation>,
    first_capture_current: bool,
) -> bool {
    use kaya_core::agents::state_registry::entry_snapshot;

    // 原采样开始时无条目：只允许在仍 vacant 时原子播种并绑定代次。
    // 若并发事件已插入条目，不得再用本帧 reconcile 或清理它。
    if let Some(source) = capture.filter(|source| {
        source
            .ticket
            .as_ref()
            .is_some_and(|ticket| ticket.began_vacant())
    }) {
        if first_capture_current
            && observation.fg_unknown.is_none()
            && source.foreground_start_verified
            && source.at == observation.frame.captured_at
            && source
                .writer_epoch
                .as_ref()
                .is_some_and(|writer| !writer.is_empty())
            && source.grid_alive.load(std::sync::atomic::Ordering::SeqCst)
        {
            if let (Some(ticket), Some(agent), Some(generation)) = (
                source.ticket.as_ref(),
                observation
                    .agent_id
                    .as_deref()
                    .filter(|agent| *agent != ANTIGRAVITY_CLI_ID),
                observation.instance_generation.as_deref(),
            ) {
                let _ = ticket.seed_first_running(agent, generation);
            }
        }
        return false;
    }
    let previous = entry_snapshot(registry, &observation.tab_id);
    if previous.is_none() {
        return false;
    }
    if let Some(previous) = previous.as_ref().filter(|previous| {
        observation
            .agent_id
            .as_deref()
            .is_some_and(|agent| agent != previous.agent_id)
    }) {
        // 真实前台换成另一agent时，不能等待debounced appeared事件才撤旧强身份。
        kaya_core::agents::state_registry::reconcile_observed_instance(
            registry,
            &observation.tab_id,
            &previous.agent_id,
            None,
        );
    }
    let agent = observation
        .agent_id
        .clone()
        .or_else(|| previous.map(|entry| entry.agent_id));
    let Some(agent) = agent else {
        return false;
    };
    let generation = observation
        .agent_id
        .as_deref()
        .filter(|agent| *agent != ANTIGRAVITY_CLI_ID)
        .and(observation.instance_generation.as_deref());
    let changed = kaya_core::agents::state_registry::reconcile_observed_instance(
        registry,
        &observation.tab_id,
        &agent,
        generation,
    );
    if captured_at.is_some() || frame_fingerprint.is_some() {
        kaya_core::agents::state_registry::record_observation_frame(
            registry,
            &observation.tab_id,
            &agent,
            generation,
            captured_at.filter(|_| generation.is_some()),
            frame_fingerprint.filter(|_| generation.is_some()),
        );
    }
    changed
}

fn emit_remote_cwd_updates(
    sink_registry: &AgentStatusSinkRegistry,
    state_registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    changed_tabs: &[String],
) {
    let mut seen = std::collections::HashSet::with_capacity(changed_tabs.len());
    for tab_id in changed_tabs {
        if !seen.insert(tab_id.as_str()) {
            continue;
        }
        let Some(entry) = kaya_core::agents::state_registry::entry_snapshot(state_registry, tab_id)
        else {
            continue;
        };
        if entry.agent_id == ANTIGRAVITY_CLI_ID
            || entry.state == kaya_core::agents::state_registry::AgentRunState::Exited
            || entry.cwd.is_none()
        {
            continue;
        }
        let Some(generation) = entry.observed_instance_generation.as_deref() else {
            continue;
        };
        if !entry.matches_cwd_owner(&entry.agent_id, generation) {
            continue;
        }
        sink_registry.emit_to(
            "remote",
            &TuiInteractionPayload {
                kind: "status_update",
                tab_id: tab_id.clone(),
                agent_id: entry.agent_id,
                excerpt: String::new(),
                options: Vec::new(),
                status: entry.ui_status,
            },
        );
    }
}

fn publish_observed_cwd(
    history: &TerminalHistoryStore,
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    observation: &TabObservation,
    captured: Option<&CapturedSafetyObservation>,
) -> bool {
    let Some(source) = captured else { return false };
    let (Some(cwd), Some(agent), Some(generation)) = (
        source.sampled_cwd.as_ref(),
        observation.agent_id.as_deref(),
        observation.instance_generation.as_deref(),
    ) else {
        return false;
    };
    let Some(entry) = kaya_core::pty::get_history_entry(history, &observation.tab_id) else {
        return false;
    };
    let Ok(entry) = entry.lock() else {
        return false;
    };
    // OSC 实变与此处都先持 history entry 锁，再写 registry。异步采样
    // 无法跨 PTY 换代，或把撤掉旧许可的目录再填回去。
    Arc::ptr_eq(&entry.alive, &source.grid_alive)
        && entry.alive.load(std::sync::atomic::Ordering::SeqCst)
        && entry.cwd_revision() == source.cwd_revision
        && kaya_core::agents::state_registry::update_observed_cwd(
            registry,
            &observation.tab_id,
            agent,
            generation,
            source.cwd_revision,
            cwd.as_deref(),
        )
}

#[derive(Clone, Default)]
struct ObservationIdentity {
    captured_at: Option<std::time::Instant>,
    frame_fingerprint: Option<String>,
    agent_id: Option<String>,
    generation: Option<String>,
}

struct CoordinationStatusSink {
    journal_ready: Arc<tokio::sync::Notify>,
    inner: Arc<dyn AgentStatusSink>,
    sender: tokio::sync::mpsc::Sender<(
        kaya_core::coordination::engine::CoordinationObservation,
        bool,
    )>,
    device_id: String,
    registry: kaya_core::agents::state_registry::AgentStateRegistry,
    observations: Arc<parking_lot::Mutex<std::collections::HashMap<String, ObservationIdentity>>>,
    // 只记已看到的真实busy→idle边沿；冷启动首个idle/status/心跳都不能接受新工作。
    semantic_edges: parking_lot::Mutex<std::collections::HashMap<String, (String, bool)>>,
}

impl CoordinationStatusSink {
    fn publish(&self, tab_id: &str, payload_agent_id: &str, kind: &str) {
        let observed = self.observations.lock().get(tab_id).cloned();
        let entry = kaya_core::agents::state_registry::entry_snapshot(&self.registry, tab_id);
        let (agent_id, generation) = if payload_agent_id.is_empty() {
            if let Some(entry) = entry.as_ref() {
                (
                    Some(entry.agent_id.clone()),
                    entry.observed_instance_generation.clone(),
                )
            } else {
                observed.as_ref().map_or((None, None), |observation| {
                    (observation.agent_id.clone(), observation.generation.clone())
                })
            }
        } else {
            let agent_id = payload_agent_id.to_owned();
            let generation = observed
                .as_ref()
                .filter(|observation| observation.agent_id.as_deref() == Some(&agent_id))
                .and_then(|observation| observation.generation.clone())
                .or_else(|| {
                    entry
                        .as_ref()
                        .filter(|entry| entry.agent_id == agent_id)
                        .and_then(|entry| entry.observed_instance_generation.clone())
                });
            (Some(agent_id), generation)
        };
        let (Some(agent_id), Some(generation)) = (agent_id, generation) else {
            return;
        };
        let observed_busy = entry.as_ref().is_some_and(|entry| {
            entry.agent_id == agent_id
                && entry.observed_instance_generation.as_deref() == Some(generation.as_str())
                && entry.observed_instance_checked
                && matches!(
                    entry.state,
                    kaya_core::agents::state_registry::AgentRunState::Busy
                        | kaya_core::agents::state_registry::AgentRunState::Waiting
                )
        });
        let event_at = entry
            .as_ref()
            .map(|entry| entry.last_event_at)
            .unwrap_or_else(std::time::SystemTime::now);
        let event_identity = format!("{}:{}:{}:{}", self.device_id, tab_id, agent_id, generation);
        let semantic_progress = {
            let mut edges = self.semantic_edges.lock();
            if edges.len() >= 512 && !edges.contains_key(tab_id) {
                edges.clear();
            }
            let previous = edges
                .entry(tab_id.to_owned())
                .or_insert_with(|| (event_identity.clone(), false));
            if previous.0 != event_identity {
                *previous = (event_identity, false);
            }
            let progress = kind == "idle" && previous.1;
            if kind == "busy" {
                previous.1 = true;
            } else if matches!(kind, "idle" | "agent_exited" | "agent_appeared") {
                previous.1 = false;
            }
            progress
        };
        let busy_observation = entry.as_ref().and_then(|entry| {
            entry
                .cancellation_history
                .observations()
                .last()
                .cloned()
                .map(|observation| {
                    (
                        entry.cancellation_history.token(observation.sequence),
                        observation,
                    )
                })
        });
        let cwd = entry
            .as_ref()
            .filter(|entry| entry.matches_cwd_owner(&agent_id, &generation))
            .and_then(|entry| entry.cwd.clone().map(std::path::PathBuf::from));
        let mut observation = kaya_core::coordination::engine::CoordinationObservation::new(
            kaya_core::coordination::model::AgentInstanceKey {
                device_id: self.device_id.clone(),
                pane_id: tab_id.to_owned(),
                agent_id,
                generation,
                native_session_id: None,
            },
            chrono::Utc::now(),
            cwd,
        );
        observation.observed_busy = observed_busy && busy_observation.is_some();
        observation.captured_at = observed.as_ref().and_then(|identity| identity.captured_at);
        observation.frame_fingerprint = observed
            .as_ref()
            .and_then(|identity| identity.frame_fingerprint.clone());
        if observed_busy {
            if let Some((token, busy)) = busy_observation {
                observation.captured_at = busy.captured_at;
                observation.frame_fingerprint = busy.frame_fingerprint.clone();
                observation.observed_at = chrono::DateTime::<chrono::Utc>::from(busy.observed_at);
                observation.history_token = Some(token);
                observation.busy_scope = Some(busy.scope);
            }
        }
        if semantic_progress {
            observation.observed_at = chrono::DateTime::<chrono::Utc>::from(event_at);
            observation.source_event_id = format!(
                "edge_{}",
                kaya_core::coordination::capabilities::stable_hash(&(
                    observation.instance.source_partition(),
                    "busy_to_idle",
                    observation.observed_at
                ))
            );
        }
        if self
            .sender
            .try_send((observation, semantic_progress))
            .is_err()
        {
            eprintln!("[coordination] observation queue full or closed");
        }
    }
}

impl AgentStatusSink for CoordinationStatusSink {
    fn on_observations(&self, observations: &[TabObservation], watcher: &InteractionWatcher) {
        self.inner.on_observations(observations, watcher);
    }
    fn on_polled_observations(
        &self,
        observations: &[TabObservation],
        watcher: &InteractionWatcher,
    ) {
        self.inner.on_polled_observations(observations, watcher);
        let pending = self
            .registry
            .lock()
            .values()
            .any(|entry| entry.has_pending_safety_observations());
        if pending {
            self.journal_ready.notify_one();
        }
    }
    fn emit(&self, payload: &TuiInteractionPayload) {
        self.inner.emit(payload);
        if payload.agent_id != ANTIGRAVITY_CLI_ID {
            self.publish(&payload.tab_id, &payload.agent_id, payload.kind);
        }
    }

    fn on_tabs_exited(&self, tabs: &[(String, String)]) {
        self.inner.on_tabs_exited(tabs);
        for (tab_id, agent_id) in tabs {
            if agent_id != ANTIGRAVITY_CLI_ID {
                self.publish(tab_id, agent_id, "agent_exited");
            }
        }
    }
}

// v2.4.0(2026-09-23):尾参新增 state_registry 后 8 参,豁免 too_many_arguments。
#[allow(clippy::too_many_arguments)]
pub fn spawn_interaction_watcher(
    app: AppHandle,
    history: TerminalHistoryStore,
    writers: TerminalWriterStore,
    // 2026-10-08(P7):不再消费用户 scrub_level —— watcher 是被动屏幕
    // 采集,excerpt / 状态行 / 菜单 label / IM 通知文本出口一律恒
    // Strict(与 llm_decide 画面摘要同口径),不受用户输出档位降级。
    // 参数保留(改 `_scrub`)是为了不动 lib.rs 调用点与既有签名。
    _scrub: Arc<tokio::sync::Mutex<ScrubLevel>>,
    idle: InteractionIdleStore,
    registry: Arc<AgentStatusSinkRegistry>,
    state_registry: kaya_core::agents::state_registry::AgentStateRegistry,
) {
    // 常驻状态注册表 sink 必须在**同步**路径注册(2026-10-17 review):
    // `AgentStatusSinkRegistry` 按注册顺序扇出,而 peer 补推路径的线性化
    // 证明依赖「RegistrySink 先写入 Exited,PeerAgentSink 再入队
    // agent_exited」。若把它留在 spawn 内,注册顺序会与 remote enable 的
    // 动态注册竞争;此处在 setup 线程内先注册,保证 peer 槽永远排在后面。
    registry.register(
        "agent_state_registry",
        std::sync::Arc::new(kaya_core::agents::state_registry::RegistrySink::new(
            state_registry.clone(),
        )),
    );
    tauri::async_runtime::spawn(async move {
        let observation_feed = app
            .try_state::<Arc<AgentObservationState>>()
            .map(|state| state.observation_feed());
        let catalog = load_catalog(); // agents.d 覆盖在启动时合并;改动需重启生效
        let (mut watcher, warnings) = InteractionWatcher::new(&catalog);
        // 绑定兜底补发的去重(v2.3.5 review MAJOR-2,见循环内注释):
        // 屏幕解析恒 None 时已补发过绑定模型状态的 (tab, agent) 集合。
        let mut fallback_only_reported: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        // 模型库 mtime 哨兵基线(2026-09-24,发版评审 I-1,见循环内注释):
        // 首轮不触发(冷启动播种已按当前绑定 finalize),之后变化才自愈。
        let mut model_lib_stamp = crate::agent_model_sync::library_file_stamp();
        let mut scrollback_generations = ScrollbackGenerationTracker::default();
        for w in warnings {
            let _ = kaya_core::app_log::io::append_line(
                "interaction_watch",
                "warn",
                serde_json::json!({ "event": "invalid_pattern", "detail": w }),
            )
            .await;
        }
        let scan_period = Duration::from_secs(POLL_INTERVAL_SECS);
        let mut interval = tokio::time::interval(scan_period);
        let launch_scan_hint = app.state::<crate::pty_tauri::PtyState>().launch_scan_hint();
        // 任务 0-D(2026-09-15):事件出口 sink 组合 —— [Tauri emit,
        // IM 主动通知];1-D(同日):第三个槽位是动态注册表,远程
        // RemoteAgentSink 随 remote enable/disable 注册/摘除,
        // 轮询循环零改动。
        // v2.4.0(2026-09-23):统一状态注册表作为常驻第四槽 sink(从不摘除;
        // 已在 spawn 之前同步注册,见函数头注释)。
        let status_sink_registry = registry.clone();
        let base_status_sink: Arc<dyn AgentStatusSink> =
            Arc::new(FanoutAgentStatusSink::new(vec![
                registry,
                Arc::new(ImNotifySink::new(&app)),
                // WebView 收到 AGY 生命周期提示时会读取权威注册表。
                Arc::new(TauriEmitSink { app: app.clone() }),
            ]));
        let observation_identities =
            Arc::new(parking_lot::Mutex::new(std::collections::HashMap::<
                String,
                ObservationIdentity,
            >::new()));
        let coordination = app
            .state::<kaya_core::llm::state::LLMState>()
            .coordination
            .clone();
        let status_sink: Arc<dyn AgentStatusSink> = if let Some(engine) = coordination.clone() {
            let (sender, mut receiver) = tokio::sync::mpsc::channel::<(
                kaya_core::coordination::engine::CoordinationObservation,
                bool,
            )>(256);
            let device_id = engine.device_id().to_owned();
            let scheduling_app = app.clone();
            let exit_writers = writers.clone();
            let journal_ready = Arc::new(tokio::sync::Notify::new());
            let journal_worker = journal_ready.clone();
            let observation_registry = state_registry.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    let message = tokio::select! {
                        message = receiver.recv() => message,
                        _ = journal_worker.notified() => {
                            // 完整消费原history；不能只发布最后一帧而遗失队列积压的中间原帧。
                            let _ = engine.sync_observed_registry(&observation_registry).await;
                            crate::coordination_scheduler_tauri::request_tick(scheduling_app.clone());
                            continue;
                        }
                    };
                    let Some((observation, semantic_progress)) = message else {
                        break;
                    };
                    let _ = engine.reconcile_observed_process_exits(&exit_writers).await;
                    let _ = engine
                        .reconcile_runtime_config_process_exits(&exit_writers)
                        .await;
                    let _ = engine.reconcile_managed_process_exits(&exit_writers).await;
                    let result = if semantic_progress {
                        let project = observation
                            .cwd
                            .as_deref()
                            .and_then(|cwd| engine.projects().enrolled_project_for_cwd(cwd));
                        let target = if let Some(project) = project {
                            crate::coordination_local_source_tauri::verified_local_target(
                                &scheduling_app,
                                &engine,
                                &project.project_id,
                            )
                            .await
                            .filter(|target| *target == observation.instance)
                        } else {
                            None
                        };
                        engine.observe_semantic_progress(observation, target).await
                    } else {
                        engine.observe(observation).await
                    };
                    if let Err(error) = result {
                        let _ = kaya_core::app_log::io::append_line(
                            "coordination",
                            "warn",
                            serde_json::json!({
                                "event": "observation_failed",
                                "code": error.code(),
                            }),
                        )
                        .await;
                    } else {
                        crate::coordination_scheduler_tauri::request_tick(scheduling_app.clone());
                    }
                }
            });
            Arc::new(CoordinationStatusSink {
                journal_ready,
                inner: base_status_sink,
                sender,
                device_id,
                registry: state_registry.clone(),
                observations: observation_identities.clone(),
                semantic_edges: Default::default(),
            })
        } else {
            base_status_sink
        };
        // v2.4.0 冷启动播种(设计 §4.1):全量重采一次灌入注册表;此后
        // agent_status_snapshot 纯读注册表,不再每叫一次就 ps + 全屏渲染。
        {
            let idle_map = idle.lock().map(|g| g.clone()).unwrap_or_default();
            // P7:恒 Strict(见 _scrub 参数注释)。
            let level = ScrubLevel::Strict;
            let entries = agent_status_entries_blocking(
                &history,
                &writers,
                &idle_map,
                &state_registry,
                level,
            );
            for e in entries {
                let state = match e.state {
                    "waiting" => kaya_core::agents::state_registry::AgentRunState::Waiting,
                    "idle" => kaya_core::agents::state_registry::AgentRunState::Idle,
                    _ => kaya_core::agents::state_registry::AgentRunState::Running,
                };
                kaya_core::agents::state_registry::seed(
                    &state_registry,
                    &e.tab_id,
                    &e.agent_id,
                    state,
                    e.excerpt,
                    e.options,
                    e.status,
                );
            }
        }
        // v2.1.10 review 修复(M-perf-2):连续无白名单 agent 命中的
        // 轮数,慢档节流见 slow_gear_skips。跳过的轮也计数(否则计数
        // 停在 31 永不前进,慢档变永久停摆)。
        let mut no_agent_rounds: u32 = 0;
        // 识别不确定诊断(2026-10-01):fg_unknown 轮次被 watcher 整轮跳过
        // (见 kaya-core poll),这里把「哪个 tab、为什么不确定」落 app_log。
        // 限速 600s/tab:抖动风暴只需要第一条证据,永久 blind 的 tab 也
        // 不至于刷屏。2026-10-01 的 kimi 2.1.1 启动期抖动(90s 内 5 次
        // Exited/Appeared)靠手工 ps 考古才定位边界,下次直接有据可查。
        let mut fg_unknown_logged: std::collections::HashMap<String, std::time::Instant> =
            std::collections::HashMap::new();
        let mut cwd_tracker = CwdSampleTracker::default();
        let mut last_full_scan = None;
        loop {
            interval.tick().await;
            let slow_skip = slow_gear_skips(no_agent_rounds);
            let launch_scan = take_launch_scan_hint(
                &launch_scan_hint,
                slow_skip,
                last_full_scan.map(|started: tokio::time::Instant| started.elapsed()),
            );
            if slow_skip && !launch_scan {
                no_agent_rounds = no_agent_rounds.saturating_add(1);
                #[cfg(feature = "isolated-test")]
                if let Ok(mut proof) = VERIFY_WATCHER_GEAR.lock() {
                    proof.tick_completed(no_agent_rounds, std::time::Instant::now());
                }
                continue;
            }
            #[cfg(feature = "isolated-test")]
            let scan_source = VERIFY_WATCHER_GEAR.lock().ok().and_then(|mut proof| {
                proof
                    .scan_started(std::time::Instant::now())
                    .map(|seq| (seq, no_agent_rounds >= SLOW_GEAR_AFTER_ROUNDS))
            });
            let started = tokio::time::Instant::now();
            if launch_scan {
                // 提前的一轮仍由真实原 tick 发起，下一轮与这次开扫至少相隔一个周期。
                interval.reset_at(started + scan_period);
            }
            last_full_scan = Some(started);
            let (observations, mut captured) = collect_observations_with_capture_at(
                &history,
                &writers,
                &catalog,
                Some(&state_registry),
                coordination.as_ref().map(|engine| engine.projects()),
                Some(&mut cwd_tracker),
                std::time::Instant::now(),
            );
            let source_update = observation_feed
                .as_ref()
                .map(|feed| feed.begin_source_update());
            // 仅延后磁盘 I/O，日志内容和本轮的原有顺序不变。
            let mut deferred_logs = Vec::new();
            // 票在途时水位不会前进；迟到失效通知可以安全与新帧比较。
            let observation_watermark = observation_feed.as_ref().map(|feed| feed.snapshot());
            #[cfg(feature = "isolated-test")]
            let scan_boundary = observation_watermark.as_ref().map(|frame| {
                (
                    frame.epoch.clone(),
                    frame.revision,
                    frame.gap || !frame.value.initialized,
                )
            });
            let previous_generations: std::collections::HashMap<_, _> =
                kaya_core::agents::state_registry::snapshot(&state_registry)
                    .into_iter()
                    .filter_map(|(pane, entry)| {
                        entry
                            .observed_instance_generation
                            .map(|generation| (pane, generation))
                    })
                    .collect();
            *observation_identities.lock() = observations
                .iter()
                .map(|observation| {
                    (
                        observation.tab_id.clone(),
                        ObservationIdentity {
                            captured_at: captured.get(&observation.tab_id).map(|frame| frame.at),
                            frame_fingerprint: captured
                                .get(&observation.tab_id)
                                .map(|frame| frame.fingerprint.clone()),
                            agent_id: observation.agent_id.clone(),
                            generation: observation.instance_generation.clone(),
                        },
                    )
                })
                .collect();
            // 首次观测到非 AGY (pane_id, generation) 时先于 state_registry 对账记录滚动基线；
            // 确认切换为无 Agent 时按 (owner_id, generation) 精准清理旧基线。
            // 本轮只同步一次，确保非 Unix 平台 AwaitingDrain 额外 clean tick 不被同轮重复触发。
            scrollback_generations.sync_observations_with_capture(&observations, &captured);
            let mut changed_cwd_tabs = Vec::new();
            let mut stale_runtime_status = Vec::with_capacity(observations.len());
            // 任何状态 finalize 之前先按实例代号对账:同 agent 换代或本轮
            // 身份读取失败都作废旧核验事实,并主动清掉卡片上的旧投影。
            for obs in &observations {
                let capture = captured.get(&obs.tab_id);
                stale_runtime_status.push(reconcile_coordination_observation(
                    &state_registry,
                    obs,
                    None,
                    None,
                    capture,
                    capture.is_some_and(|source| {
                        source
                            .ticket
                            .as_ref()
                            .is_some_and(|ticket| ticket.began_vacant())
                            && first_capture_still_current(
                                &history, &writers, &catalog, obs, source,
                            )
                    }),
                ));
                if publish_observed_cwd(&history, &state_registry, obs, capture) {
                    changed_cwd_tabs.push(obs.tab_id.clone());
                }
            }
            status_sink.on_observations(&observations, &watcher);
            for (obs, changed) in observations.iter().zip(stale_runtime_status) {
                let Some(agent) = &obs.agent_id else { continue };
                if agent == ANTIGRAVITY_CLI_ID {
                    continue;
                }
                // 同一新鲜当前帧重新解析出相同值时，延长 screen actual 事实的
                // observed_at / stale_after；值变化由 StatusUpdate/finalize 负责，
                // watcher 保留值（parse 落空）绝不刷新。
                if obs.fg_unknown.is_none() {
                    if let Some(screen) = watcher.parse_ui_status(agent, &obs.frame) {
                        let _ = kaya_core::agents::state_registry::refresh_screen_actual_facts(
                            &state_registry,
                            &obs.tab_id,
                            agent,
                            obs.instance_generation.as_deref(),
                            &screen,
                            chrono::Utc::now(),
                        );
                    }
                }
                if changed {
                    let screen = watcher
                        .parse_ui_status(agent, &obs.frame)
                        .unwrap_or_default();
                    let status = finalize_ui_status(
                        agent,
                        &obs.tab_id,
                        screen,
                        &state_registry,
                        ScrubLevel::Strict,
                    );
                    status_sink.emit(&TuiInteractionPayload {
                        kind: "status_update",
                        status: Some(status),
                        tab_id: obs.tab_id.clone(),
                        agent_id: agent.clone(),
                        excerpt: String::new(),
                        options: Vec::new(),
                    });
                }
            }
            {
                let now = std::time::Instant::now();
                for obs in &observations {
                    let Some(u) = &obs.fg_unknown else { continue };
                    let due = fg_unknown_logged.get(&obs.tab_id).is_none_or(|t| {
                        now.duration_since(*t) > std::time::Duration::from_secs(600)
                    });
                    if due {
                        fg_unknown_logged.insert(obs.tab_id.clone(), now);
                        deferred_logs.push((
                            "warn",
                            serde_json::json!({
                                "event": "fg_detect_unknown",
                                "tab_id": obs.tab_id,
                                "pgid": u.pgid,
                                "reason": u.reason,
                            }),
                        ));
                    }
                }
            }
            // 任一 tab 命中白名单前台 agent → 立即回 2s 快档;识别不确定
            // 的 tab 同算活跃(2026-10-01):不确定≠无 agent,慢档 10s 一轮
            // 会把识别恢复的延迟也拉大。
            if observations
                .iter()
                .any(|o| o.agent_id.is_some() || o.fg_unknown.is_some())
            {
                no_agent_rounds = 0;
            } else {
                no_agent_rounds = no_agent_rounds.saturating_add(1);
            }
            #[cfg(feature = "isolated-test")]
            if let Ok(mut proof) = VERIFY_WATCHER_GEAR.lock() {
                proof.tick_completed(no_agent_rounds, std::time::Instant::now());
            }
            // 无 TUI tab 也要 poll 一次(让消失的 tab 翻 resolved)——
            // collect_observations 返回空时 observations 即空 vec,语义不变。
            // P7:excerpt / 状态行出口恒 Strict(见 _scrub 参数注释)。
            let level = ScrubLevel::Strict;
            let events = watcher.poll(&observations);
            if let Some(frame) = observation_watermark {
                let mut invalidated = events
                    .iter()
                    .filter_map(|event| match event {
                        InteractionEvent::AgentAppeared { tab_id, .. }
                        | InteractionEvent::AgentExited { tab_id, .. } => Some(tab_id.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                invalidated.extend(observations.iter().filter_map(|observation| {
                    previous_generations
                        .get(&observation.tab_id)
                        .and_then(|previous| {
                            (observation.instance_generation.as_deref() != Some(previous.as_str()))
                                .then(|| observation.tab_id.clone())
                        })
                }));
                invalidated.sort();
                invalidated.dedup();
                #[cfg(feature = "isolated-test")]
                if let Some(feed) = observation_feed.as_ref() {
                    feed.invalidate_g2_setup(&invalidated);
                }
                for chunk in invalidated.chunks(128) {
                    let _ = app.emit(
                        "agents:observation-feed",
                        crate::agent_observation_commands::feed::FeedCursorDto {
                            epoch: frame.epoch.clone(),
                            revision: frame.revision.to_string(),
                            gap: false,
                            invalidated_panes: chunk.to_vec(),
                        },
                    );
                }
            }
            let source_edges = source_update.as_ref().map(|_| {
                events
                    .iter()
                    .filter_map(|event| {
                        let (tab, agent, kind) = match event {
                            InteractionEvent::Busy {
                                tab_id, agent_id, ..
                            } => (tab_id, agent_id, ObservationEdgeKind::Busy),
                            InteractionEvent::Waiting {
                                tab_id, agent_id, ..
                            } => (tab_id, agent_id, ObservationEdgeKind::Waiting),
                            InteractionEvent::Idle {
                                tab_id, agent_id, ..
                            } => (tab_id, agent_id, ObservationEdgeKind::Idle),
                            _ => return None,
                        };
                        let observation = observations.iter().find(|entry| {
                            entry.tab_id == *tab
                                && entry.agent_id.as_deref() == Some(agent.as_str())
                                && entry.fg_unknown.is_none()
                        })?;
                        let writer_registration = captured.get(tab)?.writer_epoch.as_ref()?.clone();
                        Some(ObservationEdge {
                            pane_id: tab.clone(),
                            agent_id: agent.clone(),
                            generation: observation.instance_generation.as_ref()?.clone(),
                            writer_registration,
                            native: None,
                            kind,
                        })
                    })
                    .collect::<Vec<_>>()
            });
            // 原fact与关票同registry锁；所有UI await/fanout仍在这之后。
            #[cfg(feature = "isolated-test")]
            let mut screen_capture_stamps = std::collections::HashMap::new();
            for observation in &observations {
                if let Some(source) = captured.get_mut(&observation.tab_id) {
                    #[cfg(feature = "isolated-test")]
                    if observation.fg_unknown.is_none()
                        && observation.frame.captured_at == source.at
                        && !observation.frame.frame_fingerprint.is_empty()
                    {
                        if let (Some(agent), Some(generation), Some(writer)) = (
                            observation.agent_id.as_ref(),
                            observation.instance_generation.as_ref(),
                            source.writer_epoch.as_ref(),
                        ) {
                            screen_capture_stamps.insert(
                                observation.tab_id.clone(),
                                crate::agent_observation_commands::feed::ScreenCaptureStamp {
                                    agent_id: agent.clone(),
                                    generation: generation.clone(),
                                    writer_registration: writer.clone(),
                                    captured_at: source.at,
                                    resize_generation: observation.frame.resize_generation,
                                    physical_fingerprint: source.fingerprint.clone(),
                                    cursor_hidden: observation.frame.cursor_hidden,
                                },
                            );
                        }
                    }
                    if let Some(ticket) = source.ticket.take() {
                        if observation.agent_id.as_deref() != Some(ANTIGRAVITY_CLI_ID) {
                            ticket.publish(
                                observation,
                                Some(source.at),
                                Some(std::mem::take(&mut source.fingerprint)),
                                &watcher,
                            );
                        }
                    }
                }
            }
            #[cfg(feature = "isolated-test")]
            if source_update.is_some() {
                if let Some(feed) = observation_feed.as_ref() {
                    feed.replace_screen_capture_stamps(screen_capture_stamps);
                }
            }
            // idle 回填共享状态(2026-08-21):随本轮事件更新、随观察 prune。
            let observed_ids: std::collections::HashSet<String> =
                observations.iter().map(|o| o.tab_id.clone()).collect();
            let observed: std::collections::HashSet<&str> =
                observed_ids.iter().map(String::as_str).collect();
            // v2.4.0 终审 M1(2026-09-23):tab 关闭 / PTY EOF 不发
            // AgentExited 事件,注册表条目靠这里每轮对账就地标记 Exited
            // (观察集对注册表条目是权威全集,论证见
            // state_registry::mark_tabs_missing_exited 注释)。慢档跳过的
            // 轮次不收集观察、也就不对账 —— 只延迟,不错标。
            let marked = kaya_core::agents::state_registry::mark_tabs_missing_exited(
                &state_registry,
                &observed_ids,
            );
            if !marked.is_empty() {
                scrollback_generations.clear_missing_tabs(&marked, &state_registry);
                // 2026-10-18:对账退出只通知实现了 on_tabs_exited 的 sink
                // (peer 跨机卡片),不发普通 AgentExited 事件 —— 本地语义
                // 仍是「tab 已消失」,前端绑定清理由 tab-gone 路径负责。
                status_sink.on_tabs_exited(&marked);
                deferred_logs.push((
                    "info",
                    serde_json::json!({
                        "event": "registry_reconcile_exited",
                        "marked": marked.len(),
                    }),
                ));
            }
            if let Ok(mut g) = idle.lock() {
                update_idle_store(&mut g, &events, &observed);
            }
            // 本轮 agent 退出的 tab:Tracker 清条目(旧计数对新 agent
            // 无意义,残留会导致同名 agent 重启立即误报)
            let exited_tabs: std::collections::HashSet<&str> = events
                .iter()
                .filter_map(|e| match e {
                    InteractionEvent::AgentExited { tab_id, .. } => Some(tab_id.as_str()),
                    _ => None,
                })
                .collect();
            scrollback_generations.clear_exited_tabs(exited_tabs.iter().copied());
            // 模式失配诊断(Task 5):watcher 内部的有界健康表已按
            // 「静止 + 前台 Agent + 连续零命中」逐类计数;这里只把首次
            // 达阈值的上报落一条 warn —— 载荷零正文/零 pattern 原文。
            for report in watcher.take_pattern_health_reports() {
                deferred_logs.push(("warn", pattern_miss_log_payload(&report)));
            }
            // 模型库变更自愈哨兵(2026-09-24,发版评审 I-1):v2.4.0 起
            // agent_status_snapshot 纯读注册表,注册表 ui_status 的绑定
            // 兜底模型是事件发出那一刻 finalize 的 —— 重新绑定 / 解绑 /
            // upsert / delete 之后重拉快照拿到的同样是旧值,旧「前端重拉
            // 即刷新」机制已被击穿。这里每轮对库文件 mtime 做哨兵(成本
            // 一次 stat;bound_model_display 内部 mtime 缓存 miss 才重读
            // 盘),变化时清 fallback 去重表并对「模型段来自兜底」的条目
            // 重新 finalize 重发 status_update,桌面快照 / 侧栏 /
            // agent_state / 远程全链路随事件流自愈。慢档跳过的轮次不收集
            // 观察也就不检查 —— 只延迟,不错过。keychain 里 key 的增删不
            // 改库文件 mtime(既有边界,不需处理)。
            let stamp = crate::agent_model_sync::library_file_stamp();
            if stamp != model_lib_stamp {
                model_lib_stamp = stamp;
                if let Some(engine) = coordination.as_ref() {
                    crate::agent_model_sync::refresh_coordination_model_catalog(engine);
                }
                let healed = heal_fallback_statuses_on_library_change(
                    &watcher,
                    &observations,
                    &state_registry,
                    &mut fallback_only_reported,
                    level,
                );
                if !healed.is_empty() {
                    deferred_logs.push((
                        "info",
                        serde_json::json!({
                            "event": "model_library_changed_refinalize",
                            "reemitted": healed.len(),
                        }),
                    ));
                    for p in healed {
                        status_sink.emit(&p);
                    }
                }
            }
            // 模型库绑定兜底的状态补发(v2.3.5 review MAJOR-2):watcher 的
            // StatusUpdate 只在屏幕解析出字段时发;claude-code 默认模式不
            // 渲染 ⏵⏵ 状态行,屏幕解析恒为 None(finalize_ui_status 里的
            // 模型库绑定兜底会被 parse 门挡住、永远不可达)。这里对「屏幕
            // 解析为空且 watcher 无保留状态
            // (Some→None 保留语义 —— 有保留值时完整屏幕状态仍在卡片上,
            // 不能用仅含绑定模型的状态覆盖)」的 tab 单独走 finalize:补得
            // 出非空状态才补发一条 status_update。去重键仍是屏幕解析值
            // (此分支恒 None,每 (tab, agent) 补发一次;parse 恢复 Some
            // 后交还 watcher 事件路径)。绑定变更的刷新不走这里 —— 上方
            // mtime 哨兵在库文件变化时清去重表并重新 finalize 重发,
            // 本块随后在哨兵命中轮被去重标记短路、在之后的轮次对新绑定
            // 值幂等(2026-09-24,发版评审 I-1)。
            fallback_only_reported.retain(|(tab, _)| observed.contains(tab.as_str()));
            for tab in &exited_tabs {
                fallback_only_reported.retain(|(t, _)| t.as_str() != *tab);
            }
            for obs in &observations {
                let Some(agent) = &obs.agent_id else { continue };
                if watcher.parse_ui_status(agent, &obs.frame).is_some() {
                    fallback_only_reported.remove(&(obs.tab_id.clone(), agent.clone()));
                    continue;
                }
                if watcher.has_retained_status(&obs.tab_id)
                    || fallback_only_reported.contains(&(obs.tab_id.clone(), agent.clone()))
                {
                    continue;
                }
                let finalized = compute_finalized_status(
                    agent,
                    &obs.tab_id,
                    AgentUiStatus::default(),
                    &state_registry,
                    level,
                );
                if finalized.ui.is_empty() {
                    continue;
                }
                fallback_only_reported.insert((obs.tab_id.clone(), agent.clone()));
                // 只在真正补发 status_update 时记录事实。
                record_finalized_facts(&state_registry, &obs.tab_id, agent, finalized.facts);
                status_sink.emit(&TuiInteractionPayload {
                    kind: "status_update",
                    status: Some(finalized.ui),
                    tab_id: obs.tab_id.clone(),
                    agent_id: agent.clone(),
                    excerpt: String::new(),
                    options: Vec::new(),
                });
            }
            // 先完成 PtyState 内 AGY OSC 7501 对账，使随后 agent_appeared 触发的
            // 前端即时 agent_status_snapshot 不会读到空 agy_status。
            let agy_confirmed: Vec<(&str, &str, &Arc<AtomicBool>)> = observations
                .iter()
                .filter_map(|obs| {
                    if obs.agent_id.as_deref() != Some(ANTIGRAVITY_CLI_ID) {
                        return None;
                    }
                    let gen = obs.instance_generation.as_deref()?;
                    let grid_alive = &captured.get(&obs.tab_id)?.grid_alive;
                    Some((obs.tab_id.as_str(), gen, grid_alive))
                })
                .collect();
            let reconciled_agy_statuses = app
                .state::<crate::pty_tauri::PtyState>()
                .reconcile_agy_status(agy_confirmed.iter().copied());
            for evt in events {
                let payload = match evt {
                    InteractionEvent::Waiting {
                        tab_id,
                        agent_id,
                        excerpt,
                    } => {
                        let frame = observations
                            .iter()
                            .find(|o| o.tab_id == tab_id)
                            .map(|o| o.frame.clone());
                        TuiInteractionPayload {
                            kind: "waiting",
                            // 2026-08-18 review:菜单 label 与 excerpt 同走 scrub
                            // (label 会渲染进待决策条/持久化到卡片 answer_label)。
                            options: frame
                                .as_ref()
                                .map(|frame| watcher.menu_options(&agent_id, frame))
                                .unwrap_or_default()
                                .into_iter()
                                .map(|o| MenuOption {
                                    key: o.key,
                                    label: scrub_text(&o.label, level).text,
                                })
                                .collect(),
                            tab_id,
                            agent_id,
                            excerpt: scrub_text(&excerpt, level).text,
                            status: None,
                        }
                    }
                    InteractionEvent::Resolved { tab_id } => TuiInteractionPayload {
                        kind: "resolved",
                        tab_id,
                        agent_id: String::new(),
                        excerpt: String::new(),
                        options: Vec::new(),
                        status: None,
                    },
                    InteractionEvent::Idle {
                        tab_id,
                        agent_id,
                        excerpt,
                    } => TuiInteractionPayload {
                        kind: "idle",
                        tab_id,
                        agent_id,
                        excerpt: scrub_text(&excerpt, level).text,
                        options: Vec::new(),
                        status: None,
                    },
                    // idle→busy 迁移(2026-08-21):对方开始/继续处理。
                    // 2026-09-17 起携带开工那一刻的画面摘要(侧栏 running
                    // 卡片「正在做什么」概况),与 waiting/idle 同走 scrub。
                    InteractionEvent::Busy {
                        tab_id,
                        agent_id,
                        excerpt,
                    } => TuiInteractionPayload {
                        kind: "busy",
                        tab_id,
                        agent_id,
                        excerpt: scrub_text(&excerpt, level).text,
                        options: Vec::new(),
                        status: None,
                    },
                    // 前台 agent 出现/退出(2026-08-21):chat 感知绑定失效/
                    // 新 agent 上线。无 excerpt(与画面内容无关)。
                    InteractionEvent::AgentAppeared { tab_id, agent_id } => TuiInteractionPayload {
                        kind: "agent_appeared",
                        tab_id,
                        agent_id,
                        excerpt: String::new(),
                        options: Vec::new(),
                        status: None,
                    },
                    InteractionEvent::AgentExited { tab_id, agent_id } => TuiInteractionPayload {
                        kind: "agent_exited",
                        tab_id,
                        agent_id,
                        excerpt: String::new(),
                        options: Vec::new(),
                        status: None,
                    },
                    // 状态栏解析变化(2026-09-20):模型 / thinking / 权限 /
                    // context。字符串段过 scrub;模型段屏幕缺失时走模型库
                    // 绑定兜底(finalize_ui_status)。无 excerpt/options。
                    InteractionEvent::StatusUpdate {
                        tab_id,
                        agent_id,
                        status,
                    } => {
                        // 2026-10-21(通用 Agent 配置优化 Phase 2):状态栏
                        // 解析命中「待生效确认」→ 翻卡片成「已生效」。
                        // 语义:解析值 == 期望值才算生效;解析不到不是失败
                        // (用户还没重启 agent),卡片停在「待生效确认」。
                        emit_pending_confirmations(&app, &agent_id, &status);
                        TuiInteractionPayload {
                            kind: "status_update",
                            status: Some(finalize_ui_status(
                                &agent_id,
                                &tab_id,
                                status,
                                &state_registry,
                                level,
                            )),
                            tab_id,
                            agent_id,
                            excerpt: String::new(),
                            options: Vec::new(),
                        }
                    }
                };
                // 事件日志(2026-08-17):此前全链无任何日志,前端静默丢弃时
                // 无法分辨「watcher 没发」还是「前端没消费」。只记迁移事件
                // (每 tab 每次状态变化一条),不记每轮 poll,量可控。
                deferred_logs.push((
                    "info",
                    serde_json::json!({
                        "event": "emit",
                        "kind": payload.kind,
                        "tab_id": payload.tab_id,
                        "agent_id": payload.agent_id,
                    }),
                ));
                // 任务 0-D(2026-09-15):出口经 sink 扇出 —— [Tauri emit
                // (失败静默,前端未挂载时状态机下次迁移重发),IM 主动通知
                // (channel 侧自行做开关 / kind 过滤 / 冷却 / locale 判定,
                // 失败静默)]。语义与原 app.emit + notify_interaction 逐字
                // 一致,详见各 sink 实现注释。
                status_sink.emit(&payload);
                if payload.kind == "agent_appeared" {
                    if let Some(observation) = observations.iter().find(|observation| {
                        observation.tab_id == payload.tab_id
                            && observation.agent_id.as_deref() == Some(&payload.agent_id)
                    }) {
                        reconcile_coordination_observation(
                            &state_registry,
                            observation,
                            None,
                            None,
                            None,
                            false,
                        );
                        if publish_observed_cwd(
                            &history,
                            &state_registry,
                            observation,
                            captured.get(&observation.tab_id),
                        ) {
                            changed_cwd_tabs.push(observation.tab_id.clone());
                        }
                    }
                }
            }
            // 与上述生命周期事件同轮次、紧随 RegistrySink 建档之后（并在跨机 await 之前）
            // 将已对账的 AGY OSC 状态同步进本地只读注册表并推送给 WebView。
            publish_reconciled_agy_statuses(
                &state_registry,
                reconciled_agy_statuses,
                &agy_confirmed,
                std::time::SystemTime::now(),
                |status| {
                    let _ = app.emit("agy:status", status);
                },
            );
            // 沿用目录变化的定向补推；每个 OSC prompt 本身不触碰远端运行态。
            if !changed_cwd_tabs.is_empty() {
                emit_remote_cwd_updates(&status_sink_registry, &state_registry, &changed_cwd_tabs);
                app.state::<crate::remote_tauri::RemoteState>()
                    .peer_push_tab_status(&state_registry, &changed_cwd_tabs)
                    .await;
                if let Some(git_cache) =
                    app.try_state::<crate::git_project_tauri::GitProjectCacheState>()
                {
                    let git_cache = git_cache.inner().clone();
                    for tab_id in &changed_cwd_tabs {
                        let Some((agent_id, generation, cwd_revision, sampled_cwd)) =
                            kaya_core::agents::state_registry::observed_cwd_snapshot(
                                &state_registry,
                                tab_id,
                            )
                        else {
                            continue;
                        };
                        let app_bg = app.clone();
                        let registry_bg = state_registry.clone();
                        let cache_bg = git_cache.clone();
                        let tab_bg = tab_id.clone();
                        tokio::spawn(async move {
                            let identity = cache_bg.resolve_cached(&sampled_cwd).await;
                            let (repo_key, git_branch) = match identity {
                                kaya_core::git_project::GitDirIdentity::GitRepo {
                                    repo_key,
                                    branch,
                                    ..
                                } => (Some(repo_key), branch),
                                kaya_core::git_project::GitDirIdentity::LocalGit {
                                    branch, ..
                                } => (None, branch),
                                _ => (None, None),
                            };
                            if kaya_core::agents::state_registry::set_observed_git_identity(
                                &registry_bg,
                                &tab_bg,
                                &agent_id,
                                &generation,
                                cwd_revision,
                                repo_key,
                                git_branch,
                            ) {
                                app_bg
                                    .state::<crate::remote_tauri::RemoteState>()
                                    .peer_push_tab_status(&registry_bg, &[tab_bg])
                                    .await;
                            }
                        });
                    }
                }
            }
            // 与上述生命周期事件同轮次、有序，OSC 状态同时更新本地只读注册表与 WebView。
            // 它不经过 AgentStatusSink、队列或协调观察，也不发布到远端 peer。
            let proofs = observations
                .iter()
                .filter_map(|observation| {
                    watcher
                        .runtime_idle_proof(observation)
                        .map(|proof| (observation.tab_id.clone(), proof))
                })
                .collect();
            kaya_core::agents::state_registry::replace_runtime_idle_proofs(&state_registry, proofs);
            // 结构化屏幕观察同步(2026-11-23 Task 3):watcher 每轮 poll 的
            // ScreenObservation 只读证据落入注册表。fg_unknown 轮 glue 层
            // 不放入更新集(注册表侧按「不在更新集 = 清除」收敛);同 agent +
            // 同实例代号的校验在 replace_screen_observations 内完成。
            let screen_updates: std::collections::HashMap<
                String,
                kaya_core::agents::state_registry::ScreenObservationUpdate,
            > = observations
                .iter()
                .filter(|observation| observation.fg_unknown.is_none())
                .filter_map(|observation| {
                    observation.agent_id.as_ref().map(|agent| {
                        (
                            observation.tab_id.clone(),
                            kaya_core::agents::state_registry::ScreenObservationUpdate {
                                agent_id: agent.clone(),
                                instance_generation: observation.instance_generation.clone(),
                                writer_epoch: captured
                                    .get(&observation.tab_id)
                                    .and_then(|source| source.writer_epoch.clone()),
                                observation: watcher.screen_activity(&observation.tab_id),
                            },
                        )
                    })
                })
                .collect();
            kaya_core::agents::state_registry::replace_screen_observations(
                &state_registry,
                screen_updates,
            );
            // 来源候选必须来自本轮实际扫描的同一 raw 采样，不能依赖
            // 有去抖的 AgentAppeared；源更新票持有期间 feed 水位不会前进。
            #[cfg(feature = "isolated-test")]
            if let (Some((scan_seq, slow)), Some(_), Some((epoch, revision, gap)), Some(feed)) = (
                scan_source,
                source_update.as_ref(),
                scan_boundary.as_ref(),
                observation_feed.as_ref(),
            ) {
                let mut seen = std::collections::HashSet::new();
                for observed in &observations {
                    let tab_id = &observed.tab_id;
                    if !seen.insert(tab_id.clone()) {
                        continue;
                    }
                    use crate::verify_slow_discovery::CandidateMissing as Missing;
                    let candidate = (|| -> Result<_, Missing> {
                        let mut matches = observations.iter().filter(|obs| obs.tab_id == *tab_id);
                        let observation = matches.next().ok_or(Missing::Raw)?;
                        if matches.next().is_some() || observation.fg_unknown.is_some() {
                            return Err(Missing::Raw);
                        }
                        let agent_id = observation.agent_id.as_ref().ok_or(Missing::Identity)?;
                        let generation = observation
                            .instance_generation
                            .as_ref()
                            .ok_or(Missing::Identity)?;
                        let source = captured.get(tab_id).ok_or(Missing::Capture)?;
                        let writer = source.writer_epoch.as_ref().ok_or(Missing::Capture)?;
                        let screen = watcher.screen_activity(tab_id);
                        if screen.captured_at != observation.frame.captured_at
                            || screen.captured_at != source.at
                            || screen.frame_fingerprint != observation.frame.frame_fingerprint
                            || screen.resize_generation != observation.resize_generation
                            || !source.grid_alive.load(std::sync::atomic::Ordering::SeqCst)
                        {
                            return Err(Missing::Screen);
                        }
                        let entry = kaya_core::agents::state_registry::entry_snapshot(
                            &state_registry,
                            tab_id,
                        )
                        .ok_or(Missing::Registry)?;
                        if entry.agent_id != *agent_id
                            || entry.observed_instance_generation.as_ref() != Some(generation)
                            || entry.screen_writer_epoch.as_ref() != Some(writer)
                            || entry.screen_observation.as_ref() != Some(&screen)
                        {
                            return Err(Missing::Registry);
                        }
                        let pty = app
                            .try_state::<crate::pty_tauri::PtyState>()
                            .ok_or(Missing::PtyStateUnavailable)?
                            .observation_identity_checked(tab_id)
                            .map_err(|why| match why {
                                crate::pty_tauri::PtyObservationMissing::SessionMissing => {
                                    Missing::PtySessionMissing
                                }
                                crate::pty_tauri::PtyObservationMissing::SessionAmbiguous => {
                                    Missing::PtySessionAmbiguous
                                }
                                crate::pty_tauri::PtyObservationMissing::SessionDead => {
                                    Missing::PtySessionDead
                                }
                                crate::pty_tauri::PtyObservationMissing::StoreUnavailable => {
                                    Missing::PtyStoreUnavailable
                                }
                                crate::pty_tauri::PtyObservationMissing::StoreDifferent => {
                                    Missing::PtyStoreDifferent
                                }
                            })?;
                        if pty.writer_registration != *writer {
                            return Err(Missing::PtyWriterChanged);
                        }
                        if pty.session_id.is_empty() {
                            return Err(Missing::PtySessionEmpty);
                        }
                        Ok(crate::verify_slow_discovery::Candidate {
                            pane: tab_id.clone(),
                            agent: agent_id.clone(),
                            generation: generation.clone(),
                            pty,
                            captured_at: screen.captured_at,
                            scan_seq,
                            slow,
                        })
                    })();
                    let (candidate, why) = match candidate {
                        Ok(candidate) => (Some(candidate), None),
                        Err(reason) => (None, Some(reason)),
                    };
                    feed.stage_slow_scan(tab_id, candidate, why, epoch, *revision, *gap);
                }
                feed.finish_slow_scan(&seen);
            }
            // 与本次 raw 扫描绑定的负例候选：不能把缺行或 fg_unknown 当 NoAgent。
            // 仍持本轮 source update；采样结果能否作为证明由后续读路径核验。
            #[cfg(feature = "isolated-test")]
            if let Some(feed) = observation_feed.as_ref() {
                let scan = scan_source.and_then(|(seq, slow)| {
                    let revision = source_update.as_ref()?.source_revision()?;
                    let pty_state = app.try_state::<crate::pty_tauri::PtyState>()?;
                    let rows = observations
                        .iter()
                        .map(|obs| {
                            let source = captured.get(&obs.tab_id);
                            crate::verify_cold_negative::ScanRow {
                                pane: obs.tab_id.clone(),
                                agent_present: obs.agent_id.is_some(),
                                foreground_known: obs.fg_unknown.is_none(),
                                captured_writer: source
                                    .and_then(|s| s.negative_writer_epoch.clone()),
                                process_before: source.and_then(|s| s.negative_process_before),
                                process_after: source.and_then(|s| s.negative_process_after),
                                grid_alive: source.map(|s| s.grid_alive.clone()),
                                pty: pty_state.observation_identity(&obs.tab_id),
                            }
                        })
                        .collect();
                    Some((seq, slow, revision, rows))
                });
                feed.replace_cold_negative_scan(scan);
            }
            // pattern health 同步(Task 5):per tab × 4 类快照落入注册表,
            // 供只读投影 / 设置页展示。接受条件与 screen_observation 同款
            // (同 agent + 同实例代号 + 非 Exited);未识别轮不放入更新集,
            // 注册表侧按「不在更新集 = 清除」收敛。
            let pattern_updates: std::collections::HashMap<
                String,
                kaya_core::agents::state_registry::PatternHealthUpdate,
            > = observations
                .iter()
                .filter(|observation| observation.fg_unknown.is_none())
                .filter_map(|observation| {
                    observation.agent_id.as_ref().map(|agent| {
                        (
                            observation.tab_id.clone(),
                            kaya_core::agents::state_registry::PatternHealthUpdate {
                                agent_id: agent.clone(),
                                instance_generation: observation.instance_generation.clone(),
                                entries: watcher.pattern_health(&observation.tab_id),
                            },
                        )
                    })
                })
                .collect();
            kaya_core::agents::state_registry::replace_pattern_health(
                &state_registry,
                pattern_updates,
            );
            // peer 只读投影在同轮屏幕观察与 pattern health 入库后再装配
            // (PeerAgentSink::on_polled_observations → refresh_native),避免
            // 摘要落后本轮读屏一次;waiting_tickets() 仍由循环顶部的
            // status_sink.on_observations 在一切 status_sink.emit 之前完成更新,
            // provider 调用全程不持 registry 锁。
            status_sink.on_polled_observations(&observations, &watcher);
            finish_source_then_flush_logs(
                || {
                    if let Some(update) = source_update {
                        update.finish(source_edges.unwrap_or_default());
                    }
                },
                deferred_logs,
                |(level, payload)| async move {
                    let _ =
                        kaya_core::app_log::io::append_line("interaction_watch", level, payload)
                            .await;
                },
            )
            .await;
        }
    });
}

/// chat slash 命令转发(2026-08-18):写入编程 agent 输入行前的文本
/// 形状校验 —— fail-closed,进任何锁之前先拒。规则见
/// docs/superpowers/specs/2026-08-18-chat-slash-commands-and-agent-forwarding-design.md §6.2:
/// `/` 开头、长度 2..=200 字节、无控制字符(< 0x20 或 0x7f;UTF-8
/// 多字节均 ≥ 0x80,中文参数不受影响)。回车由 write_command 追加,
/// 不取自用户输入。
///
/// R3 安全修复(H1):除 ASCII C0/DEL 外,Unicode 双向/零宽控制字符
/// (U+202A-202E 嵌入与覆盖、U+2066-2069 隔离、U+200B-200F 零宽
/// 与方向记号、U+2060-2064 不可见连接符、U+FEFF BOM)也一律拒 ——
/// 它们不渲染,可让 `/auto` 在终端/UI 上视觉呈现为另一个命令
/// (Trojan Source 式视觉欺骗),用户确认后欺骗文本被写进 PTY 执行。
///
/// 同款纪律也用于**写进 agent TUI 的其它文本**(2026-10-30 review M4:
/// 运行时配置的 picker 搜索框会原样打进模型的自定义显示名)—— 同一仓
/// 里两处「用户文本进 TUI」共用这一份判定,避免各写一套。
pub(crate) fn is_forbidden_command_char(c: char) -> bool {
    if c.is_control() {
        return true;
    }
    matches!(
        c as u32,
        0x061C // ALM(Arabic Letter Mark,bidi 记号)
        | 0x200B..=0x200F // ZWSP / ZWNJ / ZWJ / LRM / RLM
        | 0x202A..=0x202E // bidi embedding + override(LRE/RLE/PDF/LRO/RLO)
        | 0x2060..=0x2064 // word joiner / 不可见 times / plus / separator
        | 0x2066..=0x2069 // bidi isolates(LRI/RLI/FSI/PDI)
        | 0xFEFF // BOM / zero-width no-break space
        | 0xFFF9..=0xFFFB // interlinear annotation anchors(R4 补)
        | 0xE0001 // LANGUAGE TAG
        | 0xE0020..=0xE007F // tag 字符(隐形,R4 补)
    )
}

pub(crate) fn validate_agent_command_text(text: &str) -> Result<(), String> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'/') {
        return Err("命令必须以 / 开头".into());
    }
    if bytes.len() < 2 || bytes.len() > 200 {
        return Err("命令长度须在 2 到 200 字节之间".into());
    }
    if text.chars().any(is_forbidden_command_char) {
        return Err("命令不能包含控制字符(含 Unicode 双向/零宽字符)".into());
    }
    Ok(())
}

/// 追加回车(\r,PTY raw 模式 Enter)写入 —— 与用户在终端敲完命令按
/// 回车字节等价。用户文本已过 validate(无控制字符),回车只来自这里。
/// (w 是 dyn Write,方法调用无需 trait 入作用域。)
/// 命令与回车分两次写、中间隔 SUBMIT_KEY_DELAY:与 terminal_write 同理
/// (kaya_core::llm::tools::terminal_write::SUBMIT_KEY_DELAY 注释)——
/// text+\r 连发会被 kimi-code 等 TUI 的 paste-burst 兜底当整块粘贴,
/// 吞掉末尾回车,命令滞留输入行(2026-08-25 实测)。
///
/// `after_delay` 在睡眠结束后、`\r` 写出前跑(run_agent_command 传入
/// 前台 agent 复验;R4 复核:M7 同款窗口)。复验 Err 则丢弃 \r。
#[cfg(test)]
fn write_command(
    w: &mut dyn std::io::Write,
    text: &str,
    after_delay: impl FnOnce() -> Result<(), String>,
) -> std::io::Result<()> {
    write_command_fenced(w, text, after_delay, || Ok(()), None)
}

fn write_command_fenced(
    w: &mut dyn std::io::Write,
    text: &str,
    after_delay: impl FnOnce() -> Result<(), String>,
    mut before_write: impl FnMut() -> Result<(), String>,
    write_fence: Option<WriteFence<'_>>,
) -> std::io::Result<()> {
    run_with_write_fence(write_fence, || {
        before_write()?;
        w.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
        w.flush().map_err(|e| e.to_string())
    })
    .map_err(std::io::Error::other)?;
    std::thread::sleep(kaya_core::llm::tools::terminal_write::SUBMIT_KEY_DELAY);
    after_delay().map_err(std::io::Error::other)?;
    run_with_write_fence(write_fence, || {
        before_write()?;
        w.write_all(b"\r").map_err(|e| e.to_string())?;
        w.flush().map_err(|e| e.to_string())
    })
    .map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::{
        agent_targets, load_catalog, run_agent_command, validate_agent_command_text, write_command,
        InteractionWatcher, TabObservation,
    };
    use kaya_core::llm::control_grants::ControlGrantStore;
    use kaya_core::pty::history::TerminalHistoryEntry;
    use kaya_core::pty::writer_store::{TerminalWriterStore, WriterEntry};
    use kaya_core::pty::TerminalHistoryStore;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    type GateCheckFn = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

    struct LegacyPeerCommandGate {
        validate: GateCheckFn,
        final_check: GateCheckFn,
    }

    fn legacy_peer_command_gate(
        engine: kaya_core::coordination::engine::CoordinationEngine,
        coding: Arc<AtomicBool>,
        validate: GateCheckFn,
        handle: tokio::runtime::Handle,
    ) -> LegacyPeerCommandGate {
        let authority = kaya_core::llm::tools::terminal_write::legacy_write_authority(Some(engine));
        let receipt = Arc::new(parking_lot::Mutex::new(
            None::<kaya_core::coordination::work_store::GateReceipt>,
        ));
        let latest = receipt.clone();
        let coding_at_admission = coding.clone();
        let validate = Arc::new(move || {
            validate()?;
            if !coding_at_admission.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("execution_denied".into());
            }
            let permit = handle
                .block_on(authority())
                .ok_or_else(|| "execution_denied".to_owned())?;
            *latest.lock() = Some(permit);
            Ok(())
        });
        let final_check = Arc::new(move || {
            let latest = receipt
                .try_lock()
                .ok_or_else(|| "execution_denied".to_owned())?;
            if !coding.load(std::sync::atomic::Ordering::SeqCst)
                || !latest.as_ref().is_some_and(|permit| permit.is_current())
            {
                return Err("execution_denied".into());
            }
            Ok(())
        });
        LegacyPeerCommandGate {
            validate,
            final_check,
        }
    }

    #[test]
    fn validate_accepts_plain_unicode_and_boundary_len() {
        assert!(validate_agent_command_text("/auto").is_ok());
        assert!(validate_agent_command_text("/model gpt-4").is_ok());
        // UTF-8 多字节均 ≥ 0x80,控制字符检查不影响中文参数
        assert!(validate_agent_command_text("/提示 词").is_ok());
        // 恰 200 字节(1 + 199)
        assert!(validate_agent_command_text(&format!("/{}", "a".repeat(199))).is_ok());
    }

    #[test]
    fn validate_rejects_non_slash_bare_slash() {
        assert!(validate_agent_command_text("auto").is_err());
        assert!(validate_agent_command_text("1").is_err());
        assert!(validate_agent_command_text("/").is_err());
    }

    #[test]
    fn validate_rejects_control_chars_and_oversize() {
        assert!(validate_agent_command_text("/a\nb").is_err());
        assert!(validate_agent_command_text("/a\rb").is_err());
        assert!(validate_agent_command_text("/a\tb").is_err());
        assert!(validate_agent_command_text("/a\u{7f}b").is_err());
        // 201 字节超上限
        assert!(validate_agent_command_text(&format!("/{}", "a".repeat(200))).is_err());
    }

    #[test]
    fn validate_rejects_bidi_and_zero_width_chars() {
        // R3 H1:Trojan Source 视觉欺骗面 —— 这些字符不渲染,可让命令
        // 视觉呈现为另一个;一律拒。普通 Unicode(含 C1 之外的
        // 可打印多字节字符)不受影响。
        assert!(validate_agent_command_text("/mo\u{202E}del").is_err()); // RLO
        assert!(validate_agent_command_text("/auto\u{2066}").is_err()); // LRI
        assert!(validate_agent_command_text("/a\u{200B}b").is_err()); // ZWSP
        assert!(validate_agent_command_text("/a\u{FEFF}b").is_err()); // BOM
        assert!(validate_agent_command_text("/a\u{0085}b").is_err()); // C1 NEL
                                                                      // R4 补:ALM / 隐形 tag 字符 / interlinear annotation anchors
        assert!(validate_agent_command_text("/a\u{061C}b").is_err()); // ALM
        assert!(validate_agent_command_text("/a\u{E0001}b").is_err()); // LANGUAGE TAG
        assert!(validate_agent_command_text("/a\u{E0041}b").is_err()); // tag 'A'
        assert!(validate_agent_command_text("/a\u{FFF9}b").is_err()); // IAA
        assert!(validate_agent_command_text("/model deepseek-v4-flash").is_ok());
        assert!(validate_agent_command_text("/提示 词").is_ok());
    }

    #[test]
    fn write_command_appends_carriage_return() {
        let mut buf: Vec<u8> = Vec::new();
        write_command(&mut buf, "/auto", || Ok(())).unwrap();
        assert_eq!(buf, b"/auto\r");
    }

    #[test]
    fn write_command_recheck_failure_drops_cr() {
        // R4 复核(M7 同款):after_delay 复验失败 → 正文已写、\r 丢弃,
        // 调用方拿到 Err(fail closed)。
        let mut buf: Vec<u8> = Vec::new();
        let r = write_command(&mut buf, "/auto", || Err("该 tab 前台 agent 已变化".into()));
        assert!(r.is_err(), "复验失败必须 fail closed");
        assert_eq!(buf, b"/auto", "\\r 不得写出");
    }

    #[test]
    fn write_command_sends_cr_as_separate_write() {
        // 2026-08-25 paste-burst 修复回归(同 terminal_write 的
        // submit_key_written_as_separate_chunk_after_text):正文与 \r
        // 连发会被 kimi-code 等 TUI 当整块粘贴吞掉末尾回车。
        struct Rec(Vec<Vec<u8>>);
        impl std::io::Write for Rec {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.push(buf.to_vec());
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut rec = Rec(Vec::new());
        write_command(&mut rec, "/model", || Ok(())).unwrap();
        assert_eq!(
            rec.0,
            vec![b"/model".to_vec(), b"\r".to_vec()],
            "命令与回车必须分两次 write"
        );
    }

    const KIMI_WAITING_TAIL: &str = "…\n  ▶ Run this command?\n\n   $ ls src\n\n   ▶ 1. Approve once\n     2. Approve for this session\n     3. Reject\n";
    const KIMI_IDLE_TAIL: &str =
        "…\n ╭──────────╮\n │ >        │\n ╰──────────╯\n  deepseek-v4-flash thinking\n";

    #[cfg(unix)]
    #[test]
    fn local_menu_answer_retires_peer_ticket_without_observing_resolved() {
        use kaya_core::remote::peer_agent_access::{
            screen_fingerprint, waiting_tickets, INVALID_TICKET,
        };
        use std::os::fd::{FromRawFd, OwnedFd};
        struct Recorder(Arc<parking_lot::Mutex<Vec<u8>>>);
        impl std::io::Write for Recorder {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        struct Child(Box<dyn portable_pty::Child + Send + Sync>);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("kimi");
        std::os::unix::fs::symlink("/bin/cat", &binary).unwrap();
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = portable_pty::CommandBuilder::new(binary);
        command.env_clear();
        command.env("HOME", dir.path());
        let spawned = pair.slave.spawn_command(command).unwrap();
        let shell_pid = spawned.process_id();
        let _child = Child(spawned);
        drop(pair.slave);
        let fd = unsafe { OwnedFd::from_raw_fd(libc::dup(pair.master.as_raw_fd().unwrap())) };
        let tab = format!("local-menu-{}", uuid::Uuid::new_v4());
        let sink = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let writers = TerminalWriterStore::default();
        writers.insert(
            tab.clone(),
            WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(Box::new(Recorder(sink.clone())))),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: kaya_core::pty::writer_store::FgDetectFd::from_owned_with_shell_pid(
                    fd, shell_pid,
                ),
                domain: kaya_core::pty::PaneWriteDomain::new(),
            },
        );
        let history = TerminalHistoryStore::default();
        let mut entry = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        entry.set_size(24, 80);
        entry.feed(KIMI_WAITING_TAIL.as_bytes());
        history
            .lock()
            .unwrap()
            .insert(tab.clone(), Arc::new(std::sync::Mutex::new(entry)));
        let obs = super::peer_observation(&history, &writers, &tab).unwrap();
        assert_eq!(obs.agent_id.as_deref(), Some("kimi-code"));
        let generation = obs.instance_generation.clone().unwrap();
        let fingerprint = screen_fingerprint(&obs.frame.tail(super::TAIL_LINES));
        let token = {
            let mut tickets = waiting_tickets().lock().unwrap_or_else(|p| p.into_inner());
            tickets.observe(
                &tab,
                "kimi-code",
                Some(&generation),
                Some((&fingerprint, vec![])),
            );
            tickets
                .projection(&tab, "kimi-code", &generation)
                .unwrap()
                .token
                .clone()
        };
        super::run_interaction_answer(
            &history,
            &writers,
            &tab,
            "1",
            kaya_core::llm::scrub::ScrubLevel::Strict,
        )
        .unwrap();
        waiting_tickets()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .observe(
                &tab,
                "kimi-code",
                Some(&generation),
                Some((&fingerprint, vec![])),
            );
        let validate = |obs: &TabObservation| {
            waiting_tickets()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .consume(
                    &tab,
                    "kimi-code",
                    &generation,
                    &token,
                    &screen_fingerprint(&obs.frame.tail(super::TAIL_LINES)),
                )
                .map_err(str::to_owned)
        };
        let result = super::run_interaction_answer_validated(
            &history,
            &writers,
            &tab,
            "1",
            kaya_core::llm::scrub::ScrubLevel::Strict,
            std::time::Duration::from_secs(1),
            Some(&validate),
            &load_catalog(),
        );
        assert_eq!(result, Err(INVALID_TICKET.into()));
        assert_eq!(*sink.lock(), b"1", "旧票不能把回答写入下一次相同菜单");
    }

    fn obs(tab: &str, agent: Option<&str>, tail: &str) -> TabObservation {
        // 夹具一律经 from_frame/for_test:正文只由帧表达,不双作者。
        // 本文件用例不涉及 resize 归因:恒等代际 0 = 纯 hash 判定。
        TabObservation::from_frame(
            tab.into(),
            agent.map(Into::into),
            kaya_core::pty::screen_frame::ScreenFrame::for_test(tail, 0),
            None,
            None,
        )
    }

    #[test]
    fn observed_agy_panes_receive_no_programmatic_command_bytes() {
        const AGY: &str = kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID;
        struct Capture(Arc<parking_lot::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let writers = TerminalWriterStore::default();
        let panes = ["agy-a", "agy-b"].map(|id| {
            let bytes = Arc::new(parking_lot::Mutex::new(Vec::new()));
            writers.insert(
                id.into(),
                WriterEntry {
                    writer: Arc::new(parking_lot::Mutex::new(Box::new(Capture(bytes.clone())))),
                    alive: Arc::new(AtomicBool::new(true)),
                    fg_fd: dev_null_fd(),
                    domain: kaya_core::pty::PaneWriteDomain::new(),
                },
            );
            (id, bytes)
        });
        // 两个可观察的 pane 各有自己的前台实例代号和 writer。
        let observations = || {
            panes
                .iter()
                .zip(["42:1", "43:1"])
                .map(|((id, _), generation)| {
                    let mut observation = obs(id, Some(AGY), "> ");
                    observation.instance_generation = Some(generation.into());
                    observation
                })
                .collect::<Vec<_>>()
        };
        let catalog = load_catalog();
        let (mut watcher, _) = InteractionWatcher::new(&catalog);
        let displayed = super::agent_status_entries(
            &catalog,
            &mut watcher,
            &observations(),
            &Default::default(),
            &kaya_core::agents::state_registry::new_agent_state_registry(),
            kaya_core::llm::scrub::ScrubLevel::Strict,
        );
        assert_eq!(
            displayed
                .iter()
                .map(|entry| (entry.tab_id.as_str(), entry.agent_id.as_str()))
                .collect::<Vec<_>>(),
            vec![("agy-a", AGY), ("agy-b", AGY)]
        );

        // Chat 与旧队列的自报命令共用本机入口。Peer 经过同一写域，带代号和执行回执。
        let peer_receipt = || Ok(());
        for (source, text, generation, final_check) in [
            ("Chat", "/auto", None, None),
            ("queue", "report progress", None, None),
            (
                "peer",
                "run tests",
                Some("42:1"),
                Some(&peer_receipt as &dyn Fn() -> Result<(), String>),
            ),
        ] {
            let result = super::run_agent_command_with_observer_fenced(
                &writers,
                "agy-a",
                text,
                AGY,
                generation,
                None,
                &observations,
                final_check,
                &catalog,
            );
            for (id, bytes) in &panes {
                assert!(bytes.lock().is_empty(), "{source} 向 {id} 写入了 PTY 字节");
            }
            assert!(result.is_err(), "{source} 必须拒绝只读 AGY");
        }
        assert!(agent_targets(&catalog, &watcher, &observations()).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn same_cwd_agy_ptys_are_observed_and_receive_no_programmatic_input() {
        use kaya_core::agents::running::foreground_agent_outcome;
        use kaya_core::llm::agent_events::RecordingSink;
        use kaya_core::llm::control_grants::grant;
        use kaya_core::llm::locale::Locale;
        use kaya_core::llm::tool_registry::Tool;
        use kaya_core::llm::tools::terminal_write::{legacy_write_authority, TerminalWriteTool};
        use kaya_core::pty::writer_store::dup_master_fd_for_shell;

        const AGY: &str = kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID;
        struct Child(Box<dyn portable_pty::Child + Send + Sync>);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        struct PtyRecorder {
            writer: Box<dyn std::io::Write + Send>,
            bytes: Arc<parking_lot::Mutex<Vec<u8>>>,
        }
        impl std::io::Write for PtyRecorder {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                let written = self.writer.write(bytes)?;
                self.bytes.lock().extend_from_slice(&bytes[..written]);
                Ok(written)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.writer.flush()
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("agy");
        let source = directory.path().join("agy.c");
        std::fs::write(
            &source,
            r#"#include <stdio.h>
#include <string.h>
int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "--help") == 0) {
        puts("  --conversation   Resume by ID\n  acp   Start the Agent Client Protocol (ACP) stdio server");
        return 0;
    }
    while (getchar() != EOF) { }
    return 0;
}"#,
        )
        .unwrap();
        let status = std::process::Command::new("cc")
            .arg(&source)
            .arg("-o")
            .arg(&binary)
            .status()
            .unwrap();
        assert!(status.success());
        let mut catalog = kaya_core::agents::catalog::load_catalog_from(None);
        catalog
            .agents
            .iter_mut()
            .find(|entry| entry.id == AGY)
            .unwrap()
            .detect
            .command = binary.to_str().unwrap().to_owned();
        let catalog = Arc::new(catalog);
        let writers = TerminalWriterStore::default();
        let history = TerminalHistoryStore::default();
        let panes = ["agy-a", "agy-b"].map(|tab| {
            let size = portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            };
            let pair = portable_pty::native_pty_system().openpty(size).unwrap();
            let mut command = portable_pty::CommandBuilder::new(binary.as_os_str());
            command.env_clear();
            command.env("HOME", directory.path());
            command.cwd(directory.path());
            let process = Child(pair.slave.spawn_command(command).unwrap());
            let pid = process.0.process_id().unwrap();
            drop(pair.slave);
            let alive = Arc::new(AtomicBool::new(true));
            let bytes = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let fd = dup_master_fd_for_shell(pair.master.as_ref(), Some(pid)).unwrap();
            let writer = PtyRecorder {
                writer: pair.master.take_writer().unwrap(),
                bytes: bytes.clone(),
            };
            writers.insert(
                tab.into(),
                WriterEntry {
                    writer: Arc::new(parking_lot::Mutex::new(Box::new(writer))),
                    alive: alive.clone(),
                    fg_fd: fd,
                    domain: kaya_core::pty::PaneWriteDomain::new(),
                },
            );
            let mut entry = TerminalHistoryEntry::new(alive);
            entry.set_size(size.rows, size.cols);
            entry.set_cwd(directory.path().to_string_lossy().into_owned());
            entry.feed(b"> ");
            history
                .lock()
                .unwrap()
                .insert(tab.to_owned(), Arc::new(std::sync::Mutex::new(entry)));
            (process, pair.master, pid as i32, bytes)
        });
        // 启动后只等待正向原生观察，两条 PTY 都需自己的代号。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let observations = loop {
            let observations = super::collect_observations(&history, &writers, &catalog);
            if observations.len() == 2
                && observations
                    .iter()
                    .all(|o| o.agent_id.as_deref() == Some(AGY) && o.instance_generation.is_some())
            {
                break observations;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "两个前台实例必须独立可观察: {:?}",
                observations
                    .iter()
                    .map(|o| (&o.tab_id, &o.agent_id, &o.fg_unknown))
                    .collect::<Vec<_>>(),
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        };
        let observation = observations.iter().find(|o| o.tab_id == "agy-a").unwrap();
        assert_eq!(observation.agent_id.as_deref(), Some(AGY));
        let generation = observation.instance_generation.as_deref().unwrap();
        let other = observations.iter().find(|o| o.tab_id == "agy-b").unwrap();
        assert_eq!(other.agent_id.as_deref(), Some(AGY));
        assert_ne!(other.instance_generation.as_deref(), Some(generation));
        let (_, _, fd) = writers.handles("agy-a").unwrap();
        assert!(crate::coordination_tauri::verify_terminal_native_identity(
            &fd,
            &catalog,
            &kaya_core::coordination::model::AgentInstanceKey {
                device_id: "device-a".into(),
                pane_id: "agy-a".into(),
                agent_id: AGY.into(),
                generation: generation.into(),
                native_session_id: None,
            },
            panes[0].2,
        )
        .is_err());

        let (engine, actor) = kaya_core::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("pty-agy.sqlite"),
            "device-a".into(),
        )
        .unwrap();
        let sink = Arc::new(RecordingSink::default());
        let grants = kaya_core::llm::control_grants::new_control_grant_store();
        // 运行态遗留授权也不得给只读实例派发；另一 pane 同目录且仍有自己的 writer。
        grant(&grants, "agy-a", AGY.into(), panes[0].2);
        let tool = TerminalWriteTool {
            legacy_write_allowed: legacy_write_authority(Some(engine.clone())),
            writers: writers.clone(),
            grants,
            catalog: catalog.clone(),
            sink: sink.clone(),
            conversation_id: "agy-test-queue".into(),
            scrub_level: Arc::new(tokio::sync::Mutex::new(super::ScrubLevel::Strict)),
            detect: Arc::new(foreground_agent_outcome),
            max_writes_per_min: 30,
            state_registry: None,
            dedup: None,
            history: history.clone(),
            remote_bridge: None,
            strict_scrub: false,
            remote_origin: None,
        };
        let (_abort, abort_rx) = tokio::sync::watch::channel(false);
        let queue = tool
            .execute(
                serde_json::json!({"tab_id": "agy-a", "text": "summarize the repository\n"}),
                abort_rx,
                Locale::En,
            )
            .await;
        let handle = tokio::runtime::Handle::current();
        let generation = generation.to_owned();
        let (chat, answer, peer, spoofed) = tokio::task::spawn_blocking(move || {
            let gate = legacy_peer_command_gate(
                engine,
                Arc::new(AtomicBool::new(true)),
                Arc::new(|| Ok(())),
                handle,
            );
            let observe = || super::collect_observations(&history, &writers, &catalog);
            let chat = |expected| {
                super::run_agent_command_with_observer_fenced(
                    &writers, "agy-a", "/help", expected, None, None, &observe, None, &catalog,
                )
            };
            (
                chat(AGY),
                super::run_interaction_answer_validated(
                    &history,
                    &writers,
                    "agy-a",
                    "1",
                    super::ScrubLevel::Strict,
                    super::WRITE_DOMAIN_WAIT,
                    None,
                    &catalog,
                ),
                super::run_agent_command_with_observer_fenced(
                    &writers,
                    "agy-a",
                    "summarize the repository",
                    AGY,
                    Some(&generation),
                    Some(gate.validate.as_ref()),
                    &observe,
                    Some(gate.final_check.as_ref()),
                    &catalog,
                ),
                chat("kimi-code"),
            )
        })
        .await
        .unwrap();
        actor.shutdown().await.unwrap();

        for (pane, (_, _, _, bytes)) in ["agy-a", "agy-b"].iter().zip(panes.iter()) {
            assert!(bytes.lock().is_empty(), "{pane} 收到程序化写入字节");
        }
        assert!(
            matches!(queue, Err(kaya_core::llm::tool_registry::ToolError::Denied { reason, .. })
                if reason.contains("[safety:whitelist]")),
            "队列须到达真实前台能力判定",
        );
        for result in [chat, peer, spoofed] {
            assert_eq!(result, Err(super::AGENT_INPUT_UNSUPPORTED.into()));
        }
        assert_eq!(answer, Err(super::AGENT_INPUT_UNSUPPORTED.into()));
        assert!(sink.snapshot().is_empty(), "不为只读目标发起授权卡");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires locally installed real agy CLI binary"]
    async fn real_agy_binary_two_same_dir_zsh_ptys_observed_with_zero_programmatic_writes() {
        use kaya_core::agents::catalog::{load_catalog_from, ANTIGRAVITY_CLI_ID};
        use kaya_core::agents::detect::{detect_agent, find_agent_runtime_binary};
        use kaya_core::agents::running::foreground_agent_outcome;
        use kaya_core::llm::agent_events::RecordingSink;
        use kaya_core::llm::control_grants::grant;
        use kaya_core::llm::locale::Locale;
        use kaya_core::llm::tool_registry::Tool;
        use kaya_core::llm::tools::terminal_write::{legacy_write_authority, TerminalWriteTool};
        use kaya_core::pty::agy_status::{
            sample_osc7501_candidate, sample_osc7501_owner, AgyDisplay, AgyOscFilter,
            TERMINAL_REPLY,
        };
        use kaya_core::pty::writer_store::dup_master_fd_for_shell;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct RealPtyGuard {
            child: Box<dyn portable_pty::Child + Send + Sync>,
            alive: Arc<AtomicBool>,
            master: Option<Box<dyn portable_pty::MasterPty + Send>>,
            reader_handle: Option<std::thread::JoinHandle<()>>,
        }
        impl Drop for RealPtyGuard {
            fn drop(&mut self) {
                self.alive.store(false, Ordering::SeqCst);
                if let Some(pid) = self.child.process_id() {
                    unsafe {
                        libc::kill(-(pid as i32), libc::SIGTERM);
                    }
                }
                let _ = self.child.kill();
                let _ = self.child.wait();
                self.master.take();
                if let Some(handle) = self.reader_handle.take() {
                    let _ = handle.join();
                }
            }
        }

        struct GatedPtyWriter {
            inner: Arc<parking_lot::Mutex<Box<dyn std::io::Write + Send>>>,
            programmatic_bytes: Arc<parking_lot::Mutex<Vec<u8>>>,
            record_programmatic: Arc<AtomicBool>,
        }
        impl std::io::Write for GatedPtyWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.record_programmatic.load(Ordering::SeqCst) {
                    self.programmatic_bytes.lock().extend_from_slice(bytes);
                }
                let mut inner = self.inner.lock();
                inner.write(bytes)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.inner.lock().flush()
            }
        }

        let catalog = Arc::new(load_catalog_from(None));
        let agy_entry = catalog
            .agents
            .iter()
            .find(|entry| entry.id == ANTIGRAVITY_CLI_ID)
            .expect("antigravity-cli present in default catalog");
        let detected = detect_agent(agy_entry);
        assert!(detected.installed, "real agy CLI must be detected on host");
        let version = detected
            .version
            .clone()
            .expect("real agy CLI must report semver version");

        let home = std::env::var("HOME").expect("HOME env present");
        let local_bin = PathBuf::from(&home).join(".local/bin");
        let existing_path = std::env::var("PATH").unwrap_or_default();
        let search_path = if existing_path.is_empty() {
            local_bin.display().to_string()
        } else {
            format!("{}:{existing_path}", local_bin.display())
        };
        let real_agy_bin =
            find_agent_runtime_binary(agy_entry, &agy_entry.detect.command, &search_path)
                .expect("real agy runtime binary resolved");
        assert!(real_agy_bin.is_file());
        let spawn_path = format!(
            "{}:{search_path}",
            real_agy_bin
                .parent()
                .expect("agy binary has parent dir")
                .display()
        );

        let directory = tempfile::tempdir().unwrap();
        let writers = TerminalWriterStore::default();
        let history = TerminalHistoryStore::default();
        let tabs = ["agy-real-a", "agy-real-b"];
        let mut guards = Vec::new();
        let mut pane_telemetry = Vec::new();
        let mut pane_pids = Vec::new();

        for tab in tabs {
            let size = portable_pty::PtySize {
                rows: 36,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            };
            let pair = portable_pty::native_pty_system().openpty(size).unwrap();
            let mut command = portable_pty::CommandBuilder::new("/bin/zsh");
            command.arg("-l");
            command.cwd(directory.path());
            command.env("TERM", "xterm-256color");
            command.env("HOME", &home);
            if let Ok(user) = std::env::var("USER") {
                command.env("USER", user);
            }
            command.env("PATH", &spawn_path);

            let child = pair.slave.spawn_command(command).unwrap();
            let pid = child.process_id().expect("zsh shell pid") as i32;
            drop(pair.slave);

            let alive = Arc::new(AtomicBool::new(true));
            let fd = dup_master_fd_for_shell(pair.master.as_ref(), Some(pid as u32)).unwrap();
            let fd_reader =
                dup_master_fd_for_shell(pair.master.as_ref(), Some(pid as u32)).unwrap();
            let raw_writer = Arc::new(parking_lot::Mutex::new(pair.master.take_writer().unwrap()));
            let raw_writer_reply = Arc::clone(&raw_writer);
            let programmatic_bytes = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let record_programmatic = Arc::new(AtomicBool::new(false));
            let writer = GatedPtyWriter {
                inner: Arc::clone(&raw_writer),
                programmatic_bytes: Arc::clone(&programmatic_bytes),
                record_programmatic: Arc::clone(&record_programmatic),
            };
            writers.insert(
                tab.into(),
                WriterEntry {
                    writer: Arc::new(parking_lot::Mutex::new(Box::new(writer))),
                    alive: Arc::clone(&alive),
                    fg_fd: fd,
                    domain: kaya_core::pty::PaneWriteDomain::new(),
                },
            );

            let mut entry = TerminalHistoryEntry::new(Arc::clone(&alive));
            entry.set_size(size.rows, size.cols);
            entry.set_cwd(directory.path().to_string_lossy().into_owned());
            let hist_entry = Arc::new(std::sync::Mutex::new(entry));
            history
                .lock()
                .unwrap()
                .insert(tab.to_owned(), Arc::clone(&hist_entry));

            let mut reader = pair.master.try_clone_reader().unwrap();
            let agy_display = Arc::new(parking_lot::Mutex::new(AgyDisplay::default()));
            let osc7501_query_seen = Arc::new(AtomicBool::new(false));
            let osc7501_reply_verified = Arc::new(AtomicBool::new(false));
            let osc7501_reports = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
            let output_bytes = Arc::new(AtomicUsize::new(0));
            let raw_preview = Arc::new(parking_lot::Mutex::new(Vec::<u8>::new()));

            let query_flag = Arc::clone(&osc7501_query_seen);
            let reply_flag = Arc::clone(&osc7501_reply_verified);
            let reports_log = Arc::clone(&osc7501_reports);
            let bytes_counter = Arc::clone(&output_bytes);
            let preview_buf = Arc::clone(&raw_preview);
            let hist_reader = Arc::clone(&hist_entry);
            let alive_reader = Arc::clone(&alive);

            let reader_handle = std::thread::spawn(move || {
                let mut filter = AgyOscFilter::default();
                let mut buf = [0u8; 4096];
                while alive_reader.load(Ordering::SeqCst) {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            bytes_counter.fetch_add(n, Ordering::SeqCst);
                            let (visible, report) = filter.strip_with_candidate(&buf[..n], || {
                                sample_osc7501_candidate(&fd_reader)
                            });
                            let query = filter.take_query();
                            if report.is_some() || query.is_some() {
                                let mut display = agy_display.lock();
                                if let Some(rep) = report {
                                    display.record(rep);
                                    let owner = sample_osc7501_owner(&fd_reader);
                                    if let Some(status) = display.reconcile(owner) {
                                        reports_log.lock().push(format!("{:?}", status.state));
                                    } else {
                                        reports_log.lock().push("recorded".to_string());
                                    }
                                }
                                if let Some(origin) = query {
                                    query_flag.store(true, Ordering::SeqCst);
                                    if let Some(id) = display.register_query(origin) {
                                        if let Some(receipt) = display.claim_query(&id) {
                                            if receipt.verify_peer(|| true) {
                                                drop(display);
                                                reply_flag.store(true, Ordering::SeqCst);
                                                let mut w = raw_writer_reply.lock();
                                                let _ = w.write_all(TERMINAL_REPLY.as_bytes());
                                                let _ = w.flush();
                                            }
                                        }
                                    }
                                }
                            }
                            if !visible.is_empty() {
                                {
                                    let mut p = preview_buf.lock();
                                    p.extend_from_slice(&visible);
                                    if p.len() > 4096 {
                                        let drain = p.len() - 4096;
                                        p.drain(..drain);
                                    }
                                }
                                if let Ok(mut h) = hist_reader.lock() {
                                    h.feed(&visible);
                                }
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            });

            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            {
                let mut w = raw_writer.lock();
                w.write_all(b"agy\r").unwrap();
                w.flush().unwrap();
            }

            pane_pids.push(pid);
            pane_telemetry.push((
                tab,
                raw_writer,
                programmatic_bytes,
                record_programmatic,
                osc7501_query_seen,
                osc7501_reply_verified,
                osc7501_reports,
                output_bytes,
                raw_preview,
            ));
            guards.push(RealPtyGuard {
                child,
                alive,
                master: Some(pair.master),
                reader_handle: Some(reader_handle),
            });
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let observations = loop {
            let observations = super::collect_observations(&history, &writers, &catalog);
            if observations.len() == 2
                && observations.iter().all(|o| {
                    o.agent_id.as_deref() == Some(ANTIGRAVITY_CLI_ID)
                        && o.fg_unknown.is_none()
                        && o.instance_generation.is_some()
                })
            {
                break observations;
            }
            if std::time::Instant::now() >= deadline {
                let diag: Vec<String> = pane_telemetry
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let text = String::from_utf8_lossy(&t.8.lock()).into_owned();
                        format!(
                            "tab={} bytes={} query={} reply={} reports={:?} preview={:?}",
                            t.0,
                            t.7.load(Ordering::SeqCst),
                            t.4.load(Ordering::SeqCst),
                            t.5.load(Ordering::SeqCst),
                            *t.6.lock(),
                            text.chars().take(500).collect::<String>(),
                        )
                        .replace('\n', "\\n")
                            + &format!(" idx={i}")
                    })
                    .collect();
                let obs_diag: Vec<_> = observations
                    .iter()
                    .map(|o| {
                        format!(
                            "({}, {:?}, fg_unknown={:?}, gen={:?})",
                            o.tab_id, o.agent_id, o.fg_unknown, o.instance_generation
                        )
                    })
                    .collect();
                panic!("real agy failed observation within 30s; obs={obs_diag:?}; tabs={diag:?}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        };

        for (idx, guard) in guards.iter_mut().enumerate() {
            assert!(
                guard.child.try_wait().unwrap().is_none(),
                "zsh/agy child {idx} exited prematurely"
            );
        }
        for t in &pane_telemetry {
            let preview = String::from_utf8_lossy(&t.8.lock()).into_owned();
            assert!(
                !preview.contains("Failed to start: listen tcp")
                    && !preview.contains("no such host"),
                "unexpected Seatbelt network error in {}: {preview}",
                t.0
            );
            assert!(
                t.7.load(Ordering::SeqCst) > 0,
                "{} emitted zero PTY bytes",
                t.0
            );
        }

        let obs_a = observations
            .iter()
            .find(|o| o.tab_id == "agy-real-a")
            .unwrap();
        let obs_b = observations
            .iter()
            .find(|o| o.tab_id == "agy-real-b")
            .unwrap();
        let gen_a = obs_a.instance_generation.as_deref().unwrap();
        let gen_b = obs_b.instance_generation.as_deref().unwrap();
        assert_ne!(
            gen_a, gen_b,
            "same-cwd real agy instances must have distinct generations"
        );

        eprintln!(
            "[real-agy-verify] version={version} bin={} gen_a={gen_a} gen_b={gen_b} \
tab_a(bytes={}, query={}, reply={}, reports={:?}) \
tab_b(bytes={}, query={}, reply={}, reports={:?})",
            real_agy_bin.display(),
            pane_telemetry[0].7.load(Ordering::SeqCst),
            pane_telemetry[0].4.load(Ordering::SeqCst),
            pane_telemetry[0].5.load(Ordering::SeqCst),
            *pane_telemetry[0].6.lock(),
            pane_telemetry[1].7.load(Ordering::SeqCst),
            pane_telemetry[1].4.load(Ordering::SeqCst),
            pane_telemetry[1].5.load(Ordering::SeqCst),
            *pane_telemetry[1].6.lock(),
        );

        let (_, _, fd_a) = writers.handles("agy-real-a").unwrap();
        assert!(crate::coordination_tauri::verify_terminal_native_identity(
            &fd_a,
            &catalog,
            &kaya_core::coordination::model::AgentInstanceKey {
                device_id: "device-a".into(),
                pane_id: "agy-real-a".into(),
                agent_id: ANTIGRAVITY_CLI_ID.into(),
                generation: gen_a.into(),
                native_session_id: None,
            },
            pane_pids[0],
        )
        .is_err());

        let (watcher, _) = InteractionWatcher::new(&catalog);
        assert!(
            agent_targets(&catalog, &watcher, &observations).is_empty(),
            "real AGY instances must be excluded from collaborative agent_targets"
        );

        for t in &pane_telemetry {
            t.3.store(true, Ordering::SeqCst);
        }

        let (engine, actor) = kaya_core::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("pty-real-agy.sqlite"),
            "device-a".into(),
        )
        .unwrap();
        let sink = Arc::new(RecordingSink::default());
        let grants = kaya_core::llm::control_grants::new_control_grant_store();
        grant(
            &grants,
            "agy-real-a",
            ANTIGRAVITY_CLI_ID.into(),
            pane_pids[0],
        );
        let tool = TerminalWriteTool {
            legacy_write_allowed: legacy_write_authority(Some(engine.clone())),
            writers: writers.clone(),
            grants,
            catalog: catalog.clone(),
            sink: sink.clone(),
            conversation_id: "agy-real-test-queue".into(),
            scrub_level: Arc::new(tokio::sync::Mutex::new(super::ScrubLevel::Strict)),
            detect: Arc::new(foreground_agent_outcome),
            max_writes_per_min: 30,
            state_registry: None,
            dedup: None,
            history: history.clone(),
            remote_bridge: None,
            strict_scrub: false,
            remote_origin: None,
        };
        let (_abort, abort_rx) = tokio::sync::watch::channel(false);
        let queue = tool
            .execute(
                serde_json::json!({"tab_id": "agy-real-a", "text": "summarize the repository\n"}),
                abort_rx,
                Locale::En,
            )
            .await;

        let handle = tokio::runtime::Handle::current();
        let gen_a_owned = gen_a.to_owned();
        let writers_blocking = writers.clone();
        let history_blocking = history.clone();
        let catalog_blocking = catalog.clone();
        let (chat, answer, peer, spoofed) = tokio::task::spawn_blocking(move || {
            let gate = legacy_peer_command_gate(
                engine,
                Arc::new(AtomicBool::new(true)),
                Arc::new(|| Ok(())),
                handle,
            );
            let observe = || {
                super::collect_observations(&history_blocking, &writers_blocking, &catalog_blocking)
            };
            let chat = |expected| {
                super::run_agent_command_with_observer_fenced(
                    &writers_blocking,
                    "agy-real-a",
                    "/help",
                    expected,
                    None,
                    None,
                    &observe,
                    None,
                    &catalog_blocking,
                )
            };
            (
                chat(ANTIGRAVITY_CLI_ID),
                super::run_interaction_answer_validated(
                    &history_blocking,
                    &writers_blocking,
                    "agy-real-a",
                    "1",
                    super::ScrubLevel::Strict,
                    super::WRITE_DOMAIN_WAIT,
                    None,
                    &catalog_blocking,
                ),
                super::run_agent_command_with_observer_fenced(
                    &writers_blocking,
                    "agy-real-a",
                    "summarize the repository",
                    ANTIGRAVITY_CLI_ID,
                    Some(&gen_a_owned),
                    Some(gate.validate.as_ref()),
                    &observe,
                    Some(gate.final_check.as_ref()),
                    &catalog_blocking,
                ),
                chat("kimi-code"),
            )
        })
        .await
        .unwrap();
        actor.shutdown().await.unwrap();

        assert!(
            matches!(queue, Err(kaya_core::llm::tool_registry::ToolError::Denied { ref reason, .. })
                if reason.contains("[safety:whitelist]")),
            "expected [safety:whitelist] denial for real AGY, got {queue:?}",
        );
        for result in [chat, peer, spoofed] {
            assert_eq!(result, Err(super::AGENT_INPUT_UNSUPPORTED.into()));
        }
        assert_eq!(answer, Err(super::AGENT_INPUT_UNSUPPORTED.into()));
        assert!(sink.snapshot().is_empty());

        for t in &pane_telemetry {
            assert!(
                t.2.lock().is_empty(),
                "{} received unexpected programmatic bytes",
                t.0
            );
            t.3.store(false, Ordering::SeqCst);
            let mut w = t.1.lock();
            let _ = w.write_all(b"\x03\x03");
            let _ = w.flush();
        }
        drop(writers);
        drop(guards);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires locally installed real agy CLI binary"]
    async fn real_agy_binary_osc7501_and_directory_resume_e2e() {
        use kaya_core::agents::catalog::{load_catalog_from, ANTIGRAVITY_CLI_ID};
        use kaya_core::agents::detect::{detect_agent, find_agent_runtime_binary};
        use kaya_core::agents::running::foreground_agent_outcome;
        use kaya_core::llm::agent_events::RecordingSink;
        use kaya_core::llm::control_grants::grant;
        use kaya_core::llm::locale::Locale;
        use kaya_core::llm::tool_registry::Tool;
        use kaya_core::llm::tools::terminal_write::{legacy_write_authority, TerminalWriteTool};
        use kaya_core::pty::agy_status::{
            sample_osc7501_candidate, sample_osc7501_owner, AgyDisplay, AgyOscFilter,
            TERMINAL_REPLY,
        };
        use kaya_core::pty::writer_store::dup_master_fd_for_shell;
        use std::os::fd::AsRawFd;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct RealPtyGuard {
            child: Box<dyn portable_pty::Child + Send + Sync>,
            alive: Arc<AtomicBool>,
            master: Option<Box<dyn portable_pty::MasterPty + Send>>,
            reader_handle: Option<std::thread::JoinHandle<()>>,
        }
        impl Drop for RealPtyGuard {
            fn drop(&mut self) {
                self.alive.store(false, Ordering::SeqCst);
                if let Some(pid) = self.child.process_id() {
                    unsafe {
                        libc::kill(-(pid as i32), libc::SIGTERM);
                    }
                }
                let _ = self.child.kill();
                let _ = self.child.wait();
                self.master.take();
                if let Some(handle) = self.reader_handle.take() {
                    let _ = handle.join();
                }
            }
        }

        struct GatedPtyWriter {
            inner: Arc<parking_lot::Mutex<Box<dyn std::io::Write + Send>>>,
            programmatic_bytes: Arc<parking_lot::Mutex<Vec<u8>>>,
            record_programmatic: Arc<AtomicBool>,
        }
        impl std::io::Write for GatedPtyWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.record_programmatic.load(Ordering::SeqCst) {
                    self.programmatic_bytes.lock().extend_from_slice(bytes);
                }
                let mut inner = self.inner.lock();
                inner.write(bytes)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.inner.lock().flush()
            }
        }

        let catalog = Arc::new(load_catalog_from(None));
        let agy_entry = catalog
            .agents
            .iter()
            .find(|entry| entry.id == ANTIGRAVITY_CLI_ID)
            .expect("antigravity-cli present in default catalog");
        let detected = detect_agent(agy_entry);
        assert!(detected.installed, "real agy CLI must be detected on host");
        let version = detected
            .version
            .clone()
            .expect("real agy CLI must report semver version");
        let resume_cmd = agy_entry
            .effective_resume_command()
            .expect("antigravity-cli must declare resume_command");
        assert_eq!(resume_cmd, "agy -c");

        let home = std::env::var("HOME").expect("HOME env present");
        let local_bin = PathBuf::from(&home).join(".local/bin");
        let existing_path = std::env::var("PATH").unwrap_or_default();
        let search_path = if existing_path.is_empty() {
            local_bin.display().to_string()
        } else {
            format!("{}:{existing_path}", local_bin.display())
        };
        let real_agy_bin =
            find_agent_runtime_binary(agy_entry, &agy_entry.detect.command, &search_path)
                .expect("real agy runtime binary resolved");
        let spawn_path = format!(
            "{}:{search_path}",
            real_agy_bin
                .parent()
                .expect("agy binary has parent dir")
                .display()
        );

        let directory = tempfile::tempdir().unwrap();
        let writers = TerminalWriterStore::default();
        let history = TerminalHistoryStore::default();
        let tab = "agy-osc-resume";

        let size = portable_pty::PtySize {
            rows: 36,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pair = portable_pty::native_pty_system().openpty(size).unwrap();
        let mut command = portable_pty::CommandBuilder::new("/bin/zsh");
        command.arg("-l");
        command.cwd(directory.path());
        command.env("TERM", "xterm-256color");
        command.env("HOME", &home);
        if let Ok(user) = std::env::var("USER") {
            command.env("USER", user);
        }
        command.env("PATH", &spawn_path);

        let child = pair.slave.spawn_command(command).unwrap();
        let pid = child.process_id().expect("zsh shell pid") as i32;
        drop(pair.slave);

        let alive = Arc::new(AtomicBool::new(true));
        let fd = dup_master_fd_for_shell(pair.master.as_ref(), Some(pid as u32)).unwrap();
        let fd_reader = dup_master_fd_for_shell(pair.master.as_ref(), Some(pid as u32)).unwrap();
        let fd_idle = dup_master_fd_for_shell(pair.master.as_ref(), Some(pid as u32)).unwrap();
        let raw_writer = Arc::new(parking_lot::Mutex::new(pair.master.take_writer().unwrap()));
        let raw_writer_reply = Arc::clone(&raw_writer);
        let programmatic_bytes = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let record_programmatic = Arc::new(AtomicBool::new(false));
        let writer = GatedPtyWriter {
            inner: Arc::clone(&raw_writer),
            programmatic_bytes: Arc::clone(&programmatic_bytes),
            record_programmatic: Arc::clone(&record_programmatic),
        };
        writers.insert(
            tab.into(),
            WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(Box::new(writer))),
                alive: Arc::clone(&alive),
                fg_fd: fd,
                domain: kaya_core::pty::PaneWriteDomain::new(),
            },
        );

        let mut entry = TerminalHistoryEntry::new(Arc::clone(&alive));
        entry.set_size(size.rows, size.cols);
        entry.set_cwd(directory.path().to_string_lossy().into_owned());
        let hist_entry = Arc::new(std::sync::Mutex::new(entry));
        history
            .lock()
            .unwrap()
            .insert(tab.to_owned(), Arc::clone(&hist_entry));

        let mut reader = pair.master.try_clone_reader().unwrap();
        let agy_display = Arc::new(parking_lot::Mutex::new(AgyDisplay::default()));
        let osc7501_query_seen = Arc::new(AtomicBool::new(false));
        let osc7501_reply_verified = Arc::new(AtomicBool::new(false));
        let osc7501_reports = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let osc7501_raw_leaked = Arc::new(AtomicBool::new(false));
        let output_bytes = Arc::new(AtomicUsize::new(0));
        let raw_preview = Arc::new(parking_lot::Mutex::new(Vec::<u8>::new()));

        let query_flag = Arc::clone(&osc7501_query_seen);
        let reply_flag = Arc::clone(&osc7501_reply_verified);
        let reports_log = Arc::clone(&osc7501_reports);
        let leak_flag = Arc::clone(&osc7501_raw_leaked);
        let bytes_counter = Arc::clone(&output_bytes);
        let preview_buf = Arc::clone(&raw_preview);
        let hist_reader = Arc::clone(&hist_entry);
        let alive_reader = Arc::clone(&alive);

        let reader_handle = std::thread::spawn(move || {
            let mut filter = AgyOscFilter::default();
            let mut buf = [0u8; 4096];
            while alive_reader.load(Ordering::SeqCst) {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        bytes_counter.fetch_add(n, Ordering::SeqCst);
                        let (visible, report) = filter.strip_with_candidate(&buf[..n], || {
                            sample_osc7501_candidate(&fd_reader)
                        });
                        if visible.windows(7).any(|w| w == b"\x1b]7501;") {
                            leak_flag.store(true, Ordering::SeqCst);
                        }
                        let query = filter.take_query();
                        if report.is_some() || query.is_some() {
                            let mut display = agy_display.lock();
                            if let Some(rep) = report {
                                display.record(rep);
                                let owner = sample_osc7501_owner(&fd_reader);
                                if let Some(status) = display.reconcile(owner) {
                                    reports_log.lock().push(format!("{:?}", status.state));
                                } else {
                                    reports_log.lock().push("recorded".to_string());
                                }
                            }
                            if let Some(origin) = query {
                                query_flag.store(true, Ordering::SeqCst);
                                if let Some(id) = display.register_query(origin) {
                                    if let Some(receipt) = display.claim_query(&id) {
                                        if receipt.verify_peer(|| true) {
                                            drop(display);
                                            reply_flag.store(true, Ordering::SeqCst);
                                            let mut w = raw_writer_reply.lock();
                                            let _ = w.write_all(TERMINAL_REPLY.as_bytes());
                                            let _ = w.flush();
                                        }
                                    }
                                }
                            }
                        }
                        if !visible.is_empty() {
                            {
                                let mut p = preview_buf.lock();
                                p.extend_from_slice(&visible);
                                if p.len() > 8192 {
                                    let drain = p.len() - 8192;
                                    p.drain(..drain);
                                }
                            }
                            if let Ok(mut h) = hist_reader.lock() {
                                h.feed(&visible);
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });

        let mut _guard = RealPtyGuard {
            child,
            alive,
            master: Some(pair.master),
            reader_handle: Some(reader_handle),
        };

        // Phase A: Launch `agy` in interactive zsh PTY and observe startup + any OSC 7501 handshake.
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        {
            let mut w = raw_writer.lock();
            w.write_all(b"agy\r").unwrap();
            w.flush().unwrap();
        }

        let obs_1 = {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let observations = super::collect_observations(&history, &writers, &catalog);
                if let Some(obs) = observations.into_iter().find(|o| {
                    o.tab_id == tab
                        && o.agent_id.as_deref() == Some(ANTIGRAVITY_CLI_ID)
                        && o.fg_unknown.is_none()
                        && o.instance_generation.is_some()
                }) {
                    break obs;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "phase A: agy failed initial observation within 30s"
                );
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
        };
        let gen_1 = obs_1.instance_generation.clone().unwrap();

        // Give TUI ~2s to settle and check if it emits OSC 7501 query/status; also send a brief newline/Ctrl+C test if needed,
        // keeping real telemetry honest without fabricating any OSC bytes.
        let osc_deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while std::time::Instant::now() < osc_deadline {
            if osc7501_query_seen.load(Ordering::SeqCst) && !osc7501_reports.lock().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        }
        let phase_a_preview = String::from_utf8_lossy(&raw_preview.lock()).into_owned();
        assert!(
            !phase_a_preview.contains("Failed to start: listen tcp")
                && !phase_a_preview.contains("no such host"),
            "unexpected Seatbelt network error during phase A: {phase_a_preview}"
        );
        assert!(
            !osc7501_raw_leaked.load(Ordering::SeqCst),
            "raw OSC 7501 sequences must never leak into visible PTY stream"
        );
        eprintln!(
            "[real-agy-osc7501] phase=A version={version} gen_1={gen_1} visible_bytes={} query={} reply={} reports={:?}",
            output_bytes.load(Ordering::SeqCst),
            osc7501_query_seen.load(Ordering::SeqCst),
            osc7501_reply_verified.load(Ordering::SeqCst),
            *osc7501_reports.lock(),
        );

        // Phase B: Exit `agy`, verify real shell idle state (fg_pgid == shell_pid && no descendants),
        // then send directory resume command (`agy -c`) and verify new generation + zero programmatic writes.
        {
            let mut w = raw_writer.lock();
            let _ = w.write_all(b"\x03\x03");
            let _ = w.flush();
        }
        let exit_deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut sent_fallback_exit = false;
        loop {
            let obs = super::collect_observations(&history, &writers, &catalog);
            let agy_gone = obs
                .iter()
                .find(|o| o.tab_id == tab)
                .is_none_or(|o| o.agent_id.is_none());
            let fg = unsafe { libc::tcgetpgrp(fd_idle.as_fd().as_raw_fd()) };
            let rows = kaya_core::llm::driving_roster::ps_snapshot();
            let no_descendants = rows.iter().all(|r| r.ppid != pid);
            if agy_gone && fg == pid && no_descendants {
                break;
            }
            if !sent_fallback_exit
                && std::time::Instant::now() + std::time::Duration::from_secs(10) >= exit_deadline
            {
                sent_fallback_exit = true;
                let mut w = raw_writer.lock();
                let _ = w.write_all(b"\x03/exit\r");
                let _ = w.flush();
            }
            assert!(
                std::time::Instant::now() < exit_deadline,
                "agy did not return PTY to idle zsh within 15s (fg={fg}, pid={pid}, no_descendants={no_descendants})"
            );
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        }

        {
            let mut w = raw_writer.lock();
            w.write_all(format!("{resume_cmd}\r").as_bytes()).unwrap();
            w.flush().unwrap();
        }

        let obs_2 = {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let observations = super::collect_observations(&history, &writers, &catalog);
                if let Some(obs) = observations.into_iter().find(|o| {
                    o.tab_id == tab
                        && o.agent_id.as_deref() == Some(ANTIGRAVITY_CLI_ID)
                        && o.fg_unknown.is_none()
                        && o.instance_generation.as_deref().is_some_and(|g| g != gen_1)
                }) {
                    break obs;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "phase B: resumed `agy -c` failed observation with fresh generation within 30s"
                );
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
        };
        let gen_2 = obs_2.instance_generation.clone().unwrap();
        assert_ne!(gen_1, gen_2);
        eprintln!(
            "[real-agy-resume] phase=B cmd={resume_cmd:?} gen_1={gen_1} gen_2={gen_2} query={} reply={} reports={:?}",
            osc7501_query_seen.load(Ordering::SeqCst),
            osc7501_reply_verified.load(Ordering::SeqCst),
            *osc7501_reports.lock(),
        );

        // Verify local read-only boundary holds on resumed gen_2 as well (zero programmatic bytes).
        record_programmatic.store(true, Ordering::SeqCst);
        let (engine, actor) = kaya_core::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("pty-real-agy-resume.sqlite"),
            "device-a".into(),
        )
        .unwrap();
        let sink = Arc::new(RecordingSink::default());
        let grants = kaya_core::llm::control_grants::new_control_grant_store();
        grant(&grants, tab, ANTIGRAVITY_CLI_ID.into(), pid);
        let tool = TerminalWriteTool {
            legacy_write_allowed: legacy_write_authority(Some(engine.clone())),
            writers: writers.clone(),
            grants,
            catalog: catalog.clone(),
            sink: sink.clone(),
            conversation_id: "agy-resume-test-queue".into(),
            scrub_level: Arc::new(tokio::sync::Mutex::new(super::ScrubLevel::Strict)),
            detect: Arc::new(foreground_agent_outcome),
            max_writes_per_min: 30,
            state_registry: None,
            dedup: None,
            history: history.clone(),
            remote_bridge: None,
            strict_scrub: false,
            remote_origin: None,
        };
        let (_abort, abort_rx) = tokio::sync::watch::channel(false);
        let queue = tool
            .execute(
                serde_json::json!({"tab_id": tab, "text": "summarize repository\n"}),
                abort_rx,
                Locale::En,
            )
            .await;
        let handle = tokio::runtime::Handle::current();
        let writers_b = writers.clone();
        let history_b = history.clone();
        let catalog_b = catalog.clone();
        let gen_2_owned = gen_2.clone();
        let (chat, answer, peer) = tokio::task::spawn_blocking(move || {
            let gate = legacy_peer_command_gate(
                engine,
                Arc::new(AtomicBool::new(true)),
                Arc::new(|| Ok(())),
                handle,
            );
            let observe = || super::collect_observations(&history_b, &writers_b, &catalog_b);
            (
                super::run_agent_command_with_observer_fenced(
                    &writers_b,
                    tab,
                    "/help",
                    ANTIGRAVITY_CLI_ID,
                    None,
                    None,
                    &observe,
                    None,
                    &catalog_b,
                ),
                super::run_interaction_answer_validated(
                    &history_b,
                    &writers_b,
                    tab,
                    "1",
                    super::ScrubLevel::Strict,
                    super::WRITE_DOMAIN_WAIT,
                    None,
                    &catalog_b,
                ),
                super::run_agent_command_with_observer_fenced(
                    &writers_b,
                    tab,
                    "summarize repository",
                    ANTIGRAVITY_CLI_ID,
                    Some(&gen_2_owned),
                    Some(gate.validate.as_ref()),
                    &observe,
                    Some(gate.final_check.as_ref()),
                    &catalog_b,
                ),
            )
        })
        .await
        .unwrap();
        actor.shutdown().await.unwrap();

        assert!(
            matches!(queue, Err(kaya_core::llm::tool_registry::ToolError::Denied { ref reason, .. })
                if reason.contains("[safety:whitelist]")),
            "expected [safety:whitelist] denial for resumed AGY, got {queue:?}"
        );
        assert_eq!(chat, Err(super::AGENT_INPUT_UNSUPPORTED.into()));
        assert_eq!(peer, Err(super::AGENT_INPUT_UNSUPPORTED.into()));
        assert_eq!(answer, Err(super::AGENT_INPUT_UNSUPPORTED.into()));
        assert!(sink.snapshot().is_empty());
        assert!(
            programmatic_bytes.lock().is_empty(),
            "resumed AGY tab received unexpected programmatic bytes"
        );

        record_programmatic.store(false, Ordering::SeqCst);
        {
            let mut w = raw_writer.lock();
            let _ = w.write_all(b"\x03\x03");
            let _ = w.flush();
        }
        drop(writers);
        drop(_guard);
    }

    #[test]
    fn agent_targets_lists_collaborative_only_with_waiting_flag() {
        let catalog = load_catalog();
        let (watcher, _) = InteractionWatcher::new(&catalog);
        let out = agent_targets(
            &catalog,
            &watcher,
            &[
                obs("t1", Some("kimi-code"), KIMI_WAITING_TAIL),
                obs("t2", Some("kimi-code"), KIMI_IDLE_TAIL),
                obs("t3", None, "$ "),
            ],
        );
        assert_eq!(out.len(), 2, "普通 shell(None)不入列");
        assert_eq!(out[0].tab_id, "t1");
        assert!(out[0].waiting);
        assert_eq!(out[0].display_name, "Kimi Code");
        assert!(!out[1].waiting);
        assert!(out.iter().all(|t| t.tab_id != "t3"));
    }

    /// fake writer(照 writer_store.rs 测试模式):字节进 buffer 供断言。
    fn shared_writer() -> kaya_core::pty::session::SharedWriter {
        Arc::new(parking_lot::Mutex::new(
            Box::new(Vec::<u8>::new()) as Box<dyn std::io::Write + Send>
        ))
    }

    fn dev_null_fd() -> kaya_core::pty::writer_store::FgDetectFd {
        // 测试不碰 tcgetpgrp,/dev/null(unix)/ 单元占位(非 unix)顶位即可
        kaya_core::pty::writer_store::FgDetectFd::for_test()
    }

    #[test]
    fn run_agent_command_rejects_unknown_tab() {
        let out = run_agent_command(
            &TerminalHistoryStore::default(),
            &TerminalWriterStore::default(),
            "nope",
            "/auto",
            "kimi-code",
        );
        assert!(out.unwrap_err().contains("unknown tab_id"));
    }

    #[test]
    fn run_agent_command_rejects_dead_pty() {
        let writers = TerminalWriterStore::default();
        writers.insert(
            "t1".to_string(),
            WriterEntry {
                writer: shared_writer(),
                alive: Arc::new(AtomicBool::new(false)),
                fg_fd: dev_null_fd(),
                domain: kaya_core::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        let out = run_agent_command(
            &TerminalHistoryStore::default(),
            &writers,
            "t1",
            "/auto",
            "kimi-code",
        );
        assert!(out.unwrap_err().contains("PTY 已关闭"));
    }

    #[test]
    fn run_agent_command_rejects_non_agent_foreground() {
        // writer 存活 + history 有画面 → 走真实前台识别;fake fd 的
        // tcgetpgrp 必然失败 → pgid None → agent None → 拒。
        let writers = TerminalWriterStore::default();
        writers.insert(
            "t1".to_string(),
            WriterEntry {
                writer: shared_writer(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: kaya_core::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        let history = TerminalHistoryStore::default();
        {
            let mut entry = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
            entry.feed(b"$ prompt\r\n".as_slice());
            history
                .lock()
                .unwrap()
                .insert("t1".to_string(), Arc::new(std::sync::Mutex::new(entry)));
        }
        let out = run_agent_command(&history, &writers, "t1", "/auto", "kimi-code");
        assert!(out.unwrap_err().contains("前台不是受支持的 AI CLI"));
    }

    #[test]
    fn run_agent_command_rejects_bare_unknown_waiting_but_allows_idle_prose_and_closed_dialog() {
        struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let closed_dialog_idle = "…\n  ▶ Run this command?\n\n   $ ls src\n\n   ▶ 1. Approve once\n     2. Reject\n\n ╭──────────╮\n │ >        │\n ╰──────────╯\n  deepseek-v4-flash thinking\n";
        let prose_idle = "Assistant prose: Run this command?\n ╭──────────╮\n │ >        │\n ╰──────────╯\n  deepseek-v4-flash thinking\n";
        for (screen, should_allow) in [
            ("Run this command?", false),
            (prose_idle, true),
            (closed_dialog_idle, true),
        ] {
            let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
            let writers = TerminalWriterStore::default();
            writers.insert(
                "t1".into(),
                WriterEntry {
                    writer: Arc::new(parking_lot::Mutex::new(Box::new(Capture(bytes.clone())))),
                    alive: Arc::new(AtomicBool::new(true)),
                    fg_fd: dev_null_fd(),
                    domain: kaya_core::pty::pane_writer::PaneWriteDomain::new(),
                },
            );
            let observer = || {
                let mut o = obs("t1", Some("kimi-code"), screen);
                o.instance_generation = Some("42:1".into());
                vec![o]
            };
            let result = super::run_agent_command_with_observer(
                &writers,
                "t1",
                "/auto",
                "kimi-code",
                Some("42:1"),
                None,
                &observer,
            );
            assert_eq!(
                result.is_ok(),
                should_allow,
                "screen={screen:?} res={result:?}"
            );
            if should_allow {
                assert_eq!(*bytes.lock().unwrap(), b"/auto\r");
            } else {
                assert!(result.unwrap_err().contains("等待区域无法确认"));
                assert!(bytes.lock().unwrap().is_empty());
            }
        }
    }

    #[test]
    fn peer_command_generation_is_rechecked_before_body_and_submit() {
        struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        // auto-grant:写域等待后已经换代则零正文；延迟提交期间换代则不写CR。
        for (generations, expected_bytes) in [
            (["43:new", "43:new"], b"".as_slice()),
            (["42:old", "43:new"], b"run tests".as_slice()),
            (["42:old", "42:old"], b"run tests\r".as_slice()),
        ] {
            let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
            let writers = TerminalWriterStore::default();
            writers.insert(
                "t1".into(),
                WriterEntry {
                    writer: Arc::new(parking_lot::Mutex::new(Box::new(Capture(bytes.clone())))),
                    alive: Arc::new(AtomicBool::new(true)),
                    fg_fd: dev_null_fd(),
                    domain: kaya_core::pty::pane_writer::PaneWriteDomain::new(),
                },
            );
            let sampled = std::cell::Cell::new(0);
            let observer = || {
                let index = sampled.get();
                sampled.set(index + 1);
                let mut observation = obs("t1", Some("kimi-code"), KIMI_IDLE_TAIL);
                observation.instance_generation = Some(generations[index.min(1)].into());
                vec![observation]
            };
            let result = super::run_agent_command_with_observer(
                &writers,
                "t1",
                "run tests",
                "kimi-code",
                Some("42:old"),
                None,
                &observer,
            );
            assert_eq!(result.is_ok(), generations == ["42:old", "42:old"]);
            assert_eq!(*bytes.lock().unwrap(), expected_bytes);
        }
    }
    #[test]
    fn legacy_peer_gate_rechecks_entry_domain_body_and_submit() {
        struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        for denied_at in 1..=4 {
            let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
            let writers = TerminalWriterStore::default();
            writers.insert(
                "t1".into(),
                WriterEntry {
                    writer: Arc::new(parking_lot::Mutex::new(Box::new(Capture(bytes.clone())))),
                    alive: Arc::new(AtomicBool::new(true)),
                    fg_fd: dev_null_fd(),
                    domain: kaya_core::pty::pane_writer::PaneWriteDomain::new(),
                },
            );
            let calls = std::cell::Cell::new(0);
            let gate = || {
                calls.set(calls.get() + 1);
                if calls.get() == denied_at {
                    Err("execution_denied".into())
                } else {
                    Ok(())
                }
            };
            let observer = || {
                let mut value = obs("t1", Some("kimi-code"), KIMI_IDLE_TAIL);
                value.instance_generation = Some("42:old".into());
                vec![value]
            };
            let result = super::run_agent_command_with_observer(
                &writers,
                "t1",
                "run tests",
                "kimi-code",
                Some("42:old"),
                Some(&gate),
                &observer,
            );
            assert!(result.is_err());
            assert_eq!(calls.get(), denied_at);
            assert_eq!(
                *bytes.lock().unwrap(),
                if denied_at < 4 {
                    b"".to_vec()
                } else {
                    b"run tests".to_vec()
                }
            );
        }
    }

    async fn assert_legacy_peer_cutover_after_sql(cutover_at: usize, expected: &[u8]) {
        let expected = expected.to_vec();
        let directory = tempfile::tempdir().unwrap();
        let (engine, actor) = kaya_core::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite"),
            "device-a".into(),
        )
        .unwrap();
        let handle = tokio::runtime::Handle::current();
        let result = tokio::task::spawn_blocking(move || {
            struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
            impl std::io::Write for Capture {
                fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                    self.0.lock().unwrap().extend_from_slice(bytes);
                    Ok(bytes.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
            let writers = TerminalWriterStore::default();
            writers.insert(
                "t1".into(),
                WriterEntry {
                    writer: Arc::new(parking_lot::Mutex::new(Box::new(Capture(bytes.clone())))),
                    alive: Arc::new(AtomicBool::new(true)),
                    fg_fd: dev_null_fd(),
                    domain: kaya_core::pty::pane_writer::PaneWriteDomain::new(),
                },
            );
            let gate = legacy_peer_command_gate(
                engine.clone(),
                Arc::new(AtomicBool::new(true)),
                Arc::new(|| Ok(())),
                handle.clone(),
            );
            let calls = std::cell::Cell::new(0);
            let validate = || {
                calls.set(calls.get() + 1);
                (gate.validate)()?;
                if calls.get() == cutover_at {
                    handle
                        .block_on(engine.cutover_begin(
                            0,
                            kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1,
                        ))
                        .unwrap();
                }
                Ok(())
            };
            let observer = || {
                let mut observation = obs("t1", Some("kimi-code"), KIMI_IDLE_TAIL);
                observation.instance_generation = Some("42:old".into());
                vec![observation]
            };
            let result = super::run_agent_command_with_observer_fenced(
                &writers,
                "t1",
                "run tests",
                "kimi-code",
                Some("42:old"),
                Some(&validate),
                &observer,
                Some(gate.final_check.as_ref()),
                &load_catalog(),
            );
            assert!(
                result.is_err(),
                "cutover after SQL must reject later OS writes"
            );
            assert_eq!(*bytes.lock().unwrap(), expected);
            if !expected.is_empty() {
                assert!(
                    writers
                        .write_domain("t1")
                        .unwrap()
                        .0
                        .enqueue_user(1, false)
                        .is_err(),
                    "partial peer input must quarantine later user Enter"
                );
            }
        })
        .await;
        actor.shutdown().await.unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn legacy_peer_cutover_after_sql_blocks_body() {
        assert_legacy_peer_cutover_after_sql(3, b"").await;
    }

    #[tokio::test]
    async fn legacy_peer_cutover_after_sql_blocks_submit() {
        assert_legacy_peer_cutover_after_sql(4, b"run tests").await;
    }

    #[tokio::test]
    async fn legacy_peer_waiting_domain_cannot_resume_after_begin_abort_but_fresh_request_can() {
        struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let (engine, actor) = kaya_core::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite"),
            "device-a".into(),
        )
        .unwrap();
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let writers = TerminalWriterStore::default();
        let domain = kaya_core::pty::pane_writer::PaneWriteDomain::new();
        writers.insert(
            "t1".into(),
            WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(Box::new(Capture(bytes.clone())))),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: domain.clone(),
            },
        );
        let held = domain
            .acquire_until(std::time::Instant::now() + super::WRITE_DOMAIN_WAIT)
            .unwrap();
        let (admitted_tx, admitted_rx) = tokio::sync::oneshot::channel();
        let gate = legacy_peer_command_gate(
            engine.clone(),
            Arc::new(AtomicBool::new(true)),
            Arc::new(|| Ok(())),
            tokio::runtime::Handle::current(),
        );
        let old_writers = writers.clone();
        let old = tokio::task::spawn_blocking(move || {
            let admitted_tx = std::cell::RefCell::new(Some(admitted_tx));
            let validate = || {
                (gate.validate)()?;
                if let Some(sender) = admitted_tx.borrow_mut().take() {
                    sender.send(()).unwrap();
                }
                Ok(())
            };
            let observer = || {
                let mut observation = obs("t1", Some("kimi-code"), KIMI_IDLE_TAIL);
                observation.instance_generation = Some("42:old".into());
                vec![observation]
            };
            super::run_agent_command_with_observer_fenced(
                &old_writers,
                "t1",
                "old task",
                "kimi-code",
                Some("42:old"),
                Some(&validate),
                &observer,
                Some(gate.final_check.as_ref()),
                &load_catalog(),
            )
        });
        admitted_rx.await.unwrap();
        engine
            .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        engine.cutover_abort(1).await.unwrap();
        drop(held);
        let old_result = old.await.unwrap();
        let old_bytes = bytes.lock().unwrap().clone();
        let gate = legacy_peer_command_gate(
            engine.clone(),
            Arc::new(AtomicBool::new(true)),
            Arc::new(|| Ok(())),
            tokio::runtime::Handle::current(),
        );
        let fresh = tokio::task::spawn_blocking(move || {
            let observer = || {
                let mut observation = obs("t1", Some("kimi-code"), KIMI_IDLE_TAIL);
                observation.instance_generation = Some("42:old".into());
                vec![observation]
            };
            super::run_agent_command_with_observer_fenced(
                &writers,
                "t1",
                "new task",
                "kimi-code",
                Some("42:old"),
                Some(gate.validate.as_ref()),
                &observer,
                Some(gate.final_check.as_ref()),
                &load_catalog(),
            )
        })
        .await
        .unwrap();
        actor.shutdown().await.unwrap();
        assert!(
            old_result.is_err(),
            "old request must retain its initial writer epoch while waiting"
        );
        assert!(old_bytes.is_empty());
        fresh.unwrap();
        assert_eq!(*bytes.lock().unwrap(), b"new task\r");
    }

    // ---- 2026-10-30 review I1/I2:交互应答也走 per-pane 写入域 ----

    /// 交互卡片的菜单按键必须与运行时配置**互斥**:运行时配置正在
    /// Claude `/model` picker 里导航时点「waiting」卡片,那个数字键
    /// 绝不能被插进 picker 的输入行(否则后续 session-only 提交会落到
    /// 另一行上 —— 会话里真正被改掉的是 B 模型)。
    #[test]
    fn interaction_answer_waits_for_the_pane_write_domain() {
        use kaya_core::llm::scrub::ScrubLevel;

        let writers = TerminalWriterStore::default();
        let domain = kaya_core::pty::pane_writer::PaneWriteDomain::new();
        writers.insert(
            "t1".to_string(),
            WriterEntry {
                writer: shared_writer(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: domain.clone(),
            },
        );
        // 别的写路径占着域(模拟运行时配置整段 picker 操作)。
        let guard = domain.acquire().unwrap();
        let writers2 = writers.clone();
        let handle = std::thread::spawn(move || {
            super::run_interaction_answer_with_wait(
                &TerminalHistoryStore::default(),
                &writers2,
                "t1",
                "1",
                ScrubLevel::Strict,
                std::time::Duration::from_secs(5),
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            !handle.is_finished(),
            "域被占着时交互应答必须排队,不能插进去写菜单键"
        );
        drop(guard);
        // 放行后它继续走复验(画面为空 → 拒写),但**不再**是域竞争。
        let err = handle.join().unwrap().unwrap_err();
        assert!(!err.contains("正忙"), "放行后不应报域竞争: {err}");
    }

    /// 域一直被占着 → 有界等待到期报**固定**的「正忙」码(可重试),
    /// 不静默挂住(无期限 acquire 会把「界面卡住」变成事实)。
    #[test]
    fn interaction_answer_reports_busy_when_the_domain_stays_held() {
        use kaya_core::llm::scrub::ScrubLevel;

        let writers = TerminalWriterStore::default();
        let domain = kaya_core::pty::pane_writer::PaneWriteDomain::new();
        writers.insert(
            "t1".to_string(),
            WriterEntry {
                writer: shared_writer(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: domain.clone(),
            },
        );
        let guard = domain.acquire().unwrap();
        let err = super::run_interaction_answer_with_wait(
            &TerminalHistoryStore::default(),
            &writers,
            "t1",
            "1",
            ScrubLevel::Strict,
            std::time::Duration::from_millis(50),
        )
        .unwrap_err();
        drop(guard);
        assert_eq!(err, super::WRITE_DOMAIN_BUSY);
    }

    #[cfg(feature = "isolated-test")]
    #[test]
    fn isolated_watcher_gear_proof_tracks_real_scan_and_reset() {
        use super::VerifyWatcherGearState;
        let t = std::time::Instant::now();
        let mut state = VerifyWatcherGearState::default();
        assert!(state.snapshot(t).is_none());
        state.scan_started(t);
        assert!(state.snapshot(t).unwrap().in_progress);
        state.tick_completed(29, t);
        let fast = state.snapshot(t).unwrap();
        assert_eq!(fast.mode, "fast");
        assert!(!fast.in_progress);
        state.tick_completed(31, t);
        let slow = state
            .snapshot(t + std::time::Duration::from_millis(25))
            .unwrap();
        assert_eq!(slow.mode, "slow");
        assert_eq!(slow.no_agent_rounds, 31);
        assert_eq!(slow.tick_age_ms, 25);
        state.scan_started(t);
        assert!(state.snapshot(t).unwrap().in_progress);
        state.tick_completed(0, t);
        assert_eq!(state.snapshot(t).unwrap().mode, "fast");
        assert!(state
            .snapshot(t - std::time::Duration::from_millis(1))
            .is_none());
    }

    // ---- v2.1.10 review 修复(M-perf-2 慢档节流 / ps 短路)----

    #[test]
    fn slow_gear_schedule_skips_four_of_five_ticks_after_threshold() {
        use super::{slow_gear_skips, SLOW_GEAR_AFTER_ROUNDS};
        // 快档:阈值前每轮都采集
        for r in 0..SLOW_GEAR_AFTER_ROUNDS {
            assert!(!slow_gear_skips(r), "快档第 {r} 轮不得跳过");
        }
        // 慢档:阈值轮(30,5 的倍数)活跃,此后每 5 轮活跃一次
        assert!(!slow_gear_skips(SLOW_GEAR_AFTER_ROUNDS));
        for r in [31_u32, 32, 33, 34, 36, 37, 38, 39] {
            assert!(slow_gear_skips(r), "慢档第 {r} 轮应跳过");
        }
        assert!(!slow_gear_skips(35));
        assert!(!slow_gear_skips(40));
        assert!(!slow_gear_skips(100));
        // 跳过的轮也计数(见 spawn 循环),否则计数停摆慢档永不苏醒 ——
        // 这里锁「35 之后是 36-39 跳过、40 活跃」的后续节奏
        assert!(slow_gear_skips(41));
        assert!(!slow_gear_skips(45));
    }

    #[test]
    fn launch_scan_hint_waits_for_a_full_interval_and_is_consumed_once() {
        use super::{take_launch_scan_hint, POLL_INTERVAL_SECS};
        use std::{
            sync::atomic::{AtomicBool, Ordering},
            time::Duration,
        };
        let hint = AtomicBool::new(true);
        let period = Duration::from_secs(POLL_INTERVAL_SECS);
        assert!(!take_launch_scan_hint(&hint, true, Some(period / 2)));
        assert!(hint.load(Ordering::Acquire));
        assert!(take_launch_scan_hint(&hint, true, Some(period)));
        assert!(!take_launch_scan_hint(&hint, true, Some(period)));
    }

    #[test]
    fn regular_scan_absorbs_a_launch_scan_hint_without_rephasing() {
        use super::take_launch_scan_hint;
        use std::sync::atomic::{AtomicBool, Ordering};
        let hint = AtomicBool::new(true);
        assert!(!take_launch_scan_hint(&hint, false, None));
        assert!(!hint.load(Ordering::Acquire));
    }

    #[test]
    fn collect_observations_without_writer_handles_never_guesses_agent() {
        // M-perf-2 短路的结果不变量:没有任何 writer 句柄 → 全部 tab
        // pgid=None → ps 快照被跳过(结果与空快照逐字节等价)——
        // tab 有画面照常入列,agent 恒 None(fail-closed,不猜)。
        let history = TerminalHistoryStore::default();
        {
            let mut entry = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
            entry.feed(b"$ prompt\r\n".as_slice());
            history
                .lock()
                .unwrap()
                .insert("t1".to_string(), Arc::new(std::sync::Mutex::new(entry)));
        }
        let catalog = load_catalog();
        let obs = super::collect_observations(&history, &TerminalWriterStore::default(), &catalog);
        assert_eq!(obs.len(), 1);
        assert_eq!(obs[0].tab_id, "t1");
        assert!(obs[0].agent_id.is_none(), "无前台探测起点不得猜 agent");
        // 2026-10-01 三态分流:无句柄是「识别不确定」(watcher 整轮跳过),
        // 不是「确认无 agent」。
        assert_eq!(
            obs[0].fg_unknown,
            Some(kaya_core::agents::running::FgUnknown {
                pgid: None,
                reason: "no_fg_handle"
            })
        );
        assert!(obs[0].frame.text.contains("$ prompt"));
    }

    #[test]
    fn osc_cwd_change_revokes_current_path_and_discards_inflight_sample() {
        use kaya_core::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, seed, AgentRunState,
        };

        let tab = Some("cwd-pane".to_owned());
        let pane = tab.as_deref().unwrap();
        let history = TerminalHistoryStore::default();
        let alive = Arc::new(AtomicBool::new(true));
        let entry = Arc::new(std::sync::Mutex::new(TerminalHistoryEntry::new(
            alive.clone(),
        )));
        history.lock().unwrap().insert(pane.into(), entry.clone());
        let registry = new_agent_state_registry();
        seed(
            &registry,
            pane,
            "codex",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, pane, "codex", Some("42:1"));
        let observation = TabObservation::from_frame(
            pane.into(),
            Some("codex".into()),
            kaya_core::pty::screen_frame::ScreenFrame::for_test("", 0),
            Some("42:1".into()),
            None,
        );

        crate::history_tauri::record_tab_cwd(&history, &registry, &tab, "/local");
        let mut source = super::CapturedSafetyObservation {
            at: std::time::Instant::now(),
            fingerprint: String::new(),
            ticket: None,
            writer_epoch: None,
            #[cfg(feature = "isolated-test")]
            negative_writer_epoch: None,
            #[cfg(feature = "isolated-test")]
            negative_process_before: None,
            #[cfg(feature = "isolated-test")]
            negative_process_after: None,
            foreground_start_verified: false,
            grid_alive: alive,
            cwd_revision: entry.lock().unwrap().cwd_revision(),
            sampled_cwd: Some(Some("/verified".into())),
            owner_id: None,
            fg_fd: None,
        };
        assert!(super::publish_observed_cwd(
            &history,
            &registry,
            &observation,
            Some(&source)
        ));
        crate::history_tauri::record_tab_cwd(&history, &registry, &tab, "/local");
        assert_eq!(registry.lock()[pane].cwd.as_deref(), Some("/verified"));

        crate::history_tauri::record_tab_cwd(&history, &registry, &tab, "/local-changed");
        assert!(registry.lock()[pane].cwd.is_none());
        assert!(!super::publish_observed_cwd(
            &history,
            &registry,
            &observation,
            Some(&source)
        ));
        assert!(registry.lock()[pane].cwd.is_none());

        source.cwd_revision = entry.lock().unwrap().cwd_revision();
        source.sampled_cwd = Some(Some("/verified-new".into()));
        assert!(super::publish_observed_cwd(
            &history,
            &registry,
            &observation,
            Some(&source)
        ));
        assert_eq!(registry.lock()[pane].cwd.as_deref(), Some("/verified-new"));
    }

    #[test]
    fn cwd_resample_uses_separate_bounded_intervals_and_is_idempotent() {
        use kaya_core::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, seed, AgentRunState,
        };
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        let history = kaya_core::pty::new_terminal_history_store();
        let pane = "tab-cwd-resample";
        let tab =
            kaya_core::pty::history::TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        let alive = tab.alive.clone();
        let entry = Arc::new(std::sync::Mutex::new(tab));
        history.lock().unwrap().insert(pane.into(), entry.clone());

        let registry = new_agent_state_registry();
        seed(
            &registry,
            pane,
            "codex",
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, pane, "codex", Some("42:1"));
        let observation = TabObservation::from_frame(
            pane.into(),
            Some("codex".into()),
            kaya_core::pty::screen_frame::ScreenFrame::for_test("", 0),
            Some("42:1".into()),
            None,
        );
        let t0 = std::time::Instant::now();
        let mut tracker = super::CwdSampleTracker::default();
        assert!(super::should_sample_observed_cwd(
            &registry,
            pane,
            "codex",
            "42:1",
            0,
            Some(&tracker),
            t0
        ));

        let mut source = super::CapturedSafetyObservation {
            at: t0,
            fingerprint: String::new(),
            ticket: None,
            writer_epoch: None,
            #[cfg(feature = "isolated-test")]
            negative_writer_epoch: None,
            #[cfg(feature = "isolated-test")]
            negative_process_before: None,
            #[cfg(feature = "isolated-test")]
            negative_process_after: None,
            foreground_start_verified: false,
            grid_alive: alive,
            cwd_revision: 0,
            sampled_cwd: Some(None),
            owner_id: None,
            fg_fd: None,
        };
        assert!(!super::publish_observed_cwd(
            &history,
            &registry,
            &observation,
            Some(&source)
        ));
        tracker.record(pane, "42:1", t0);

        // 未知目录在 2s 间隔前节流，满 2s 后允许同 revision 重采恢复 None -> Some
        assert!(!super::should_sample_observed_cwd(
            &registry,
            pane,
            "codex",
            "42:1",
            0,
            Some(&tracker),
            t0 + Duration::from_secs(1)
        ));
        let t_unknown_due = t0 + super::UNKNOWN_CWD_RESAMPLE_INTERVAL;
        assert!(super::should_sample_observed_cwd(
            &registry,
            pane,
            "codex",
            "42:1",
            0,
            Some(&tracker),
            t_unknown_due
        ));
        source.sampled_cwd = Some(Some("/work/a".into()));
        assert!(super::publish_observed_cwd(
            &history,
            &registry,
            &observation,
            Some(&source)
        ));
        tracker.record(pane, "42:1", t_unknown_due);
        let rev_after_a = registry.lock()[pane].cwd_revision();

        // 已确认目录走更长刷新间隔（12s），未到期前不重采
        assert!(!super::should_sample_observed_cwd(
            &registry,
            pane,
            "codex",
            "42:1",
            0,
            Some(&tracker),
            t_unknown_due + super::UNKNOWN_CWD_RESAMPLE_INTERVAL
        ));
        let t_confirmed_due = t_unknown_due + super::CONFIRMED_CWD_RESAMPLE_INTERVAL;
        assert!(super::should_sample_observed_cwd(
            &registry,
            pane,
            "codex",
            "42:1",
            0,
            Some(&tracker),
            t_confirmed_due
        ));

        // 同 revision + 相同目录保持幂等，不触发变更、不递增 cwd_revision
        assert!(!super::publish_observed_cwd(
            &history,
            &registry,
            &observation,
            Some(&source)
        ));
        assert_eq!(registry.lock()[pane].cwd_revision(), rev_after_a);

        // 同 revision + 目录实际变更 Some(a) -> Some(b)
        source.sampled_cwd = Some(Some("/work/b".into()));
        assert!(super::publish_observed_cwd(
            &history,
            &registry,
            &observation,
            Some(&source)
        ));
        assert_eq!(registry.lock()[pane].cwd.as_deref(), Some("/work/b"));
        assert!(registry.lock()[pane].cwd_revision() > rev_after_a);

        // 活跃裁剪按 (tab_id, generation) 保留并清掉过期键
        tracker.record(pane, "41:1", t0);
        tracker.retain_active(&[observation]);
        assert!(tracker
            .last_sampled
            .contains_key(&(pane.into(), "42:1".into())));
        assert!(!tracker
            .last_sampled
            .contains_key(&(pane.into(), "41:1".into())));
    }

    #[test]
    fn newly_appeared_agent_delivers_verified_cwd_to_remote_spa_and_filters_agy() {
        use super::{AgentStatusSink, TuiInteractionPayload, ANTIGRAVITY_CLI_ID};
        use kaya_core::agents::state_registry::{new_agent_state_registry, RegistrySink};
        use kaya_core::remote::agent_sink::{RemoteAgentSink, RemoteDownlink};
        use std::sync::atomic::AtomicBool;

        #[derive(Default)]
        struct TestDownlink(std::sync::Mutex<Vec<serde_json::Value>>);
        impl RemoteDownlink for TestDownlink {
            fn send_frame(&self, payload: serde_json::Value) {
                self.0.lock().unwrap().push(payload);
            }
        }

        let history = kaya_core::pty::new_terminal_history_store();
        let tab_collab =
            kaya_core::pty::history::TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        let alive_collab = tab_collab.alive.clone();
        let rev_collab = tab_collab.cwd_revision();
        history.lock().unwrap().insert(
            "pane-collab".into(),
            Arc::new(std::sync::Mutex::new(tab_collab)),
        );

        let tab_agy =
            kaya_core::pty::history::TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        let alive_agy = tab_agy.alive.clone();
        let rev_agy = tab_agy.cwd_revision();
        history
            .lock()
            .unwrap()
            .insert("pane-agy".into(), Arc::new(std::sync::Mutex::new(tab_agy)));

        let state_registry = new_agent_state_registry();
        let sink_registry = super::AgentStatusSinkRegistry::new();
        let downlink = Arc::new(TestDownlink::default());
        sink_registry.register(
            "agent_state_registry",
            Arc::new(RegistrySink::new(state_registry.clone())),
        );
        sink_registry.register(
            "remote",
            Arc::new(RemoteAgentSink::new(
                downlink.clone(),
                state_registry.clone(),
            )),
        );

        let collab_appeared = TuiInteractionPayload {
            kind: "agent_appeared",
            tab_id: "pane-collab".into(),
            agent_id: "kimi-code".into(),
            excerpt: String::new(),
            options: vec![],
            status: None,
        };
        let agy_appeared = TuiInteractionPayload {
            kind: "agent_appeared",
            tab_id: "pane-agy".into(),
            agent_id: ANTIGRAVITY_CLI_ID.into(),
            excerpt: String::new(),
            options: vec![],
            status: None,
        };
        sink_registry.emit(&collab_appeared);
        sink_registry.emit(&agy_appeared);

        let collab_obs = TabObservation::from_frame(
            "pane-collab".into(),
            Some("kimi-code".into()),
            kaya_core::pty::screen_frame::ScreenFrame::for_test("", 0),
            Some("42:1".into()),
            None,
        );
        let collab_cap = super::CapturedSafetyObservation {
            at: std::time::Instant::now(),
            fingerprint: String::new(),
            ticket: None,
            writer_epoch: None,
            #[cfg(feature = "isolated-test")]
            negative_writer_epoch: None,
            #[cfg(feature = "isolated-test")]
            negative_process_before: None,
            #[cfg(feature = "isolated-test")]
            negative_process_after: None,
            foreground_start_verified: false,
            grid_alive: alive_collab,
            cwd_revision: rev_collab,
            sampled_cwd: Some(Some("/Users/dev/collab-repo".into())),
            owner_id: None,
            fg_fd: None,
        };
        super::reconcile_coordination_observation(
            &state_registry,
            &collab_obs,
            None,
            None,
            None,
            false,
        );
        let mut changed_cwd_tabs = Vec::new();
        assert!(super::publish_observed_cwd(
            &history,
            &state_registry,
            &collab_obs,
            Some(&collab_cap)
        ));
        changed_cwd_tabs.push("pane-collab".to_owned());

        let agy_obs = TabObservation::from_frame(
            "pane-agy".into(),
            Some(ANTIGRAVITY_CLI_ID.into()),
            kaya_core::pty::screen_frame::ScreenFrame::for_test("", 0),
            Some("99:1".into()),
            None,
        );
        let agy_cap = super::CapturedSafetyObservation {
            at: std::time::Instant::now(),
            fingerprint: String::new(),
            ticket: None,
            writer_epoch: None,
            #[cfg(feature = "isolated-test")]
            negative_writer_epoch: None,
            #[cfg(feature = "isolated-test")]
            negative_process_before: None,
            #[cfg(feature = "isolated-test")]
            negative_process_after: None,
            foreground_start_verified: false,
            grid_alive: alive_agy,
            cwd_revision: rev_agy,
            sampled_cwd: Some(Some("/Users/dev/agy-local".into())),
            owner_id: None,
            fg_fd: None,
        };
        super::reconcile_coordination_observation(
            &state_registry,
            &agy_obs,
            None,
            None,
            None,
            false,
        );
        assert!(!super::publish_observed_cwd(
            &history,
            &state_registry,
            &agy_obs,
            Some(&agy_cap)
        ));
        changed_cwd_tabs.push("pane-agy".to_owned());

        super::emit_remote_cwd_updates(&sink_registry, &state_registry, &changed_cwd_tabs);
        let frames = downlink.0.lock().unwrap().clone();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["tab_id"], "pane-collab");
        assert_eq!(frames[0]["state"], "appeared");
        assert_eq!(frames[1]["tab_id"], "pane-collab");
        assert_eq!(frames[1]["state"], "status_update");
        assert_eq!(frames[1]["cwd"], "/Users/dev/collab-repo");
    }

    #[test]
    fn sync_agy_registry_observation_updates_local_read_only_state_without_opening_remote() {
        use super::{sync_agy_registry_status, ANTIGRAVITY_CLI_ID};
        use kaya_core::agents::state_registry::{
            entry_snapshot, new_agent_state_registry, AgentRunState,
        };
        use kaya_core::pty::agy_status::AgyTurnStatus;

        let reg = new_agent_state_registry();
        kaya_core::agents::state_registry::seed(
            &reg,
            "pane-agy",
            ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        sync_agy_registry_status(
            &reg,
            "pane-agy",
            Some(AgyTurnStatus::Waiting),
            Some("/tmp/agy-proj".into()),
            std::time::SystemTime::now(),
        );
        let snap = entry_snapshot(&reg, "pane-agy").unwrap();
        assert_eq!(snap.agy_status, Some(AgyTurnStatus::Waiting));
        assert_eq!(snap.cwd.as_deref(), Some("/tmp/agy-proj"));
        assert!(!snap.matches_cwd_owner(ANTIGRAVITY_CLI_ID, "100:1"));
    }

    #[test]
    fn emit_remote_cwd_updates_preserves_ui_status_for_same_tick_coalescing() {
        use super::{AgentStatusSink, AgentUiStatus, TuiInteractionPayload};
        use kaya_core::agents::state_registry::{new_agent_state_registry, RegistrySink};
        use kaya_core::remote::agent_sink::{RemoteAgentSink, RemoteDownlink};
        use std::sync::atomic::AtomicBool;

        #[derive(Default)]
        struct TestDownlink(std::sync::Mutex<Vec<serde_json::Value>>);
        impl RemoteDownlink for TestDownlink {
            fn send_frame(&self, payload: serde_json::Value) {
                self.0.lock().unwrap().push(payload);
            }
        }

        let history = kaya_core::pty::new_terminal_history_store();
        let tab =
            kaya_core::pty::history::TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        let alive = tab.alive.clone();
        let rev = tab.cwd_revision();
        history
            .lock()
            .unwrap()
            .insert("pane-1".into(), Arc::new(std::sync::Mutex::new(tab)));

        let state_registry = new_agent_state_registry();
        let sink_registry = super::AgentStatusSinkRegistry::new();
        let downlink = Arc::new(TestDownlink::default());
        sink_registry.register(
            "agent_state_registry",
            Arc::new(RegistrySink::new(state_registry.clone())),
        );
        sink_registry.register(
            "remote",
            Arc::new(RemoteAgentSink::new(
                downlink.clone(),
                state_registry.clone(),
            )),
        );

        let ui_status = AgentUiStatus {
            model: Some("claude-sonnet-4-5".into()),
            thinking: Some("high".into()),
            permission: Some("acceptEdits".into()),
            context_pct: Some(42),
            context_detail: Some("42k / 100k".into()),
        };

        sink_registry.emit(&TuiInteractionPayload {
            kind: "agent_appeared",
            tab_id: "pane-1".into(),
            agent_id: "claude-code".into(),
            excerpt: String::new(),
            options: vec![],
            status: None,
        });
        sink_registry.emit(&TuiInteractionPayload {
            kind: "status_update",
            tab_id: "pane-1".into(),
            agent_id: "claude-code".into(),
            excerpt: String::new(),
            options: vec![],
            status: Some(ui_status),
        });

        let obs = TabObservation::from_frame(
            "pane-1".into(),
            Some("claude-code".into()),
            kaya_core::pty::screen_frame::ScreenFrame::for_test("", 0),
            Some("42:1".into()),
            None,
        );
        let cap = super::CapturedSafetyObservation {
            at: std::time::Instant::now(),
            fingerprint: String::new(),
            ticket: None,
            writer_epoch: None,
            #[cfg(feature = "isolated-test")]
            negative_writer_epoch: None,
            #[cfg(feature = "isolated-test")]
            negative_process_before: None,
            #[cfg(feature = "isolated-test")]
            negative_process_after: None,
            foreground_start_verified: false,
            grid_alive: alive,
            cwd_revision: rev,
            sampled_cwd: Some(Some("/Users/dev/project".into())),
            owner_id: None,
            fg_fd: None,
        };
        super::reconcile_coordination_observation(&state_registry, &obs, None, None, None, false);
        assert!(super::publish_observed_cwd(
            &history,
            &state_registry,
            &obs,
            Some(&cap)
        ));

        super::emit_remote_cwd_updates(&sink_registry, &state_registry, &["pane-1".into()]);
        let frames = downlink.0.lock().unwrap().clone();
        assert_eq!(frames.len(), 3);
        let cwd_frame = &frames[2];
        assert_eq!(cwd_frame["tab_id"], "pane-1");
        assert_eq!(cwd_frame["state"], "status_update");
        assert_eq!(cwd_frame["cwd"], "/Users/dev/project");
        assert_eq!(cwd_frame["status"]["model"], "claude-sonnet-4-5");
        assert_eq!(cwd_frame["status"]["thinking"], "high");
        assert_eq!(cwd_frame["status"]["permission"], "acceptEdits");
        assert_eq!(cwd_frame["status"]["context_pct"], 42);
        assert_eq!(cwd_frame["status"]["context_detail"], "42k / 100k");
    }

    // ---- idle 回填共享状态(2026-08-21,子任务 2)----

    use super::{
        interaction_idle_now, update_idle_store, IdleEntry, InteractionEvent, InteractionIdleStore,
    };

    fn idle_evt(tab: &str, excerpt: &str) -> InteractionEvent {
        InteractionEvent::Idle {
            tab_id: tab.into(),
            agent_id: "kimi-code".into(),
            excerpt: excerpt.into(),
        }
    }

    #[test]
    fn idle_store_records_on_idle_and_clears_on_busy_waiting_resolved_exited() {
        let mut store = std::collections::HashMap::new();
        let observed: std::collections::HashSet<&str> = ["t1"].into_iter().collect();
        // Idle 事件 → 记录(指纹 = excerpt,新条目 missing_rounds = 0)
        update_idle_store(&mut store, &[idle_evt("t1", "│ > │")], &observed);
        assert_eq!(
            store.get("t1"),
            Some(&IdleEntry {
                agent_id: "kimi-code".into(),
                excerpt: "│ > │".into(),
                missing_rounds: 0,
            })
        );
        // Busy(画面重新活动)→ 清除
        update_idle_store(
            &mut store,
            &[InteractionEvent::Busy {
                tab_id: "t1".into(),
                agent_id: "kimi-code".into(),
                excerpt: String::new(),
            }],
            &observed,
        );
        assert!(store.is_empty(), "busy 推翻「空闲」,记录必须清除");
        // 新一轮 idle → 重新记录;Waiting(开始等决策)→ 清除
        update_idle_store(&mut store, &[idle_evt("t1", "│ > │")], &observed);
        update_idle_store(
            &mut store,
            &[InteractionEvent::Waiting {
                tab_id: "t1".into(),
                agent_id: "kimi-code".into(),
                excerpt: "Run?".into(),
            }],
            &observed,
        );
        assert!(store.is_empty(), "waiting 时不再空闲");
        // Resolved / AgentExited 同样清除
        update_idle_store(&mut store, &[idle_evt("t1", "│ > │")], &observed);
        update_idle_store(
            &mut store,
            &[InteractionEvent::Resolved {
                tab_id: "t1".into(),
            }],
            &observed,
        );
        assert!(store.is_empty(), "resolved 清除");
        update_idle_store(&mut store, &[idle_evt("t1", "│ > │")], &observed);
        update_idle_store(
            &mut store,
            &[InteractionEvent::AgentExited {
                tab_id: "t1".into(),
                agent_id: "kimi-code".into(),
            }],
            &observed,
        );
        assert!(store.is_empty(), "agent 退出后「跑完了」是 stale,必须清除");
    }

    #[test]
    fn idle_store_prunes_tabs_no_longer_observed() {
        // tab 关闭不产生任何事件(tab-gone 路径),靠 observed 集合 prune
        // 防泄漏 / 防 stale 回填。去抖(2026-08-21 review R2):单轮缺失
        // 保留(瞬时采样失败不丢回填),连续两轮缺失才删。
        let mut store = std::collections::HashMap::new();
        let observed: std::collections::HashSet<&str> = ["t1", "t2"].into_iter().collect();
        update_idle_store(
            &mut store,
            &[idle_evt("t1", "a"), idle_evt("t2", "b")],
            &observed,
        );
        assert_eq!(store.len(), 2);
        let still_alive: std::collections::HashSet<&str> = ["t2"].into_iter().collect();
        // 第 1 轮缺失:保留(单轮 live_snapshot/ps 瞬时失败不应删记录)
        update_idle_store(&mut store, &[], &still_alive);
        assert!(store.contains_key("t1"), "单轮缺失必须保留(去抖)");
        assert!(store.contains_key("t2"));
        // 第 2 轮缺失:prune
        update_idle_store(&mut store, &[], &still_alive);
        assert!(!store.contains_key("t1"), "连续两轮缺失才 prune");
        assert!(store.contains_key("t2"));
    }

    #[test]
    fn idle_store_missing_rounds_reset_on_reappear() {
        // 去抖计数复位(2026-08-21 review R2):缺失 1 轮后重新出现的 tab,
        // 计数归零 —— 之后需重新累计满两轮缺失才会被 prune(否则瞬时
        // 失败的 1 轮会被继承,下次缺失首轮就误删)。
        let mut store = std::collections::HashMap::new();
        let both: std::collections::HashSet<&str> = ["t1", "t2"].into_iter().collect();
        let only_t2: std::collections::HashSet<&str> = ["t2"].into_iter().collect();
        update_idle_store(
            &mut store,
            &[idle_evt("t1", "a"), idle_evt("t2", "b")],
            &both,
        );
        // t1 缺失 1 轮(采样瞬时失败)→ 保留且计数累计到 1
        update_idle_store(&mut store, &[], &only_t2);
        assert!(store.contains_key("t1"));
        assert_eq!(store.get("t1").unwrap().missing_rounds, 1);
        // t1 重新出现 → 计数清零
        update_idle_store(&mut store, &[], &both);
        assert!(store.contains_key("t1"));
        assert_eq!(store.get("t1").unwrap().missing_rounds, 0);
        // 再缺失:第 1 轮仍保留(计数从 0 重新累计)
        update_idle_store(&mut store, &[], &only_t2);
        assert!(store.contains_key("t1"), "重新出现后计数清零,缺失 1 轮不删");
        // 第 2 轮缺失才删
        update_idle_store(&mut store, &[], &only_t2);
        assert!(!store.contains_key("t1"), "重新累计满两轮缺失才删");
    }

    #[test]
    fn idle_store_appeared_does_not_clear() {
        // appeared 无清除职责:前任 agent 的 Exited 已清过;新 agent 上线
        // 时该 tab 本就不可能有 idle 记录,这里锁「不误清」的语义。
        let mut store = std::collections::HashMap::new();
        let observed: std::collections::HashSet<&str> = ["t1"].into_iter().collect();
        update_idle_store(&mut store, &[idle_evt("t1", "a")], &observed);
        update_idle_store(
            &mut store,
            &[InteractionEvent::AgentAppeared {
                tab_id: "t1".into(),
                agent_id: "claude-code".into(),
            }],
            &observed,
        );
        assert!(store.contains_key("t1"));
    }

    // ---- 模式失配诊断(Task 5:零正文)----

    /// Task 5:失配日志的载荷只允许固定诊断字段(tab_id / agent_id /
    /// category / misses / rows / cols / reason_code),零屏幕正文、零
    /// pattern 原文 —— 即使原始帧带 SECRET 与卡号也一样。
    #[test]
    fn pattern_health_has_no_screen_body() {
        use kaya_core::pty::interaction_watch::{
            InteractionWatcher, PatternCategory, PatternHealthReason, PATTERN_HEALTH_MISS_ROUNDS,
        };
        let mut watcher = InteractionWatcher::new(&load_catalog()).0;
        let secret = "…\n unrecognized static prompt line\n SECRETVALUE 4111 1111 1111 1111\n";
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS {
            watcher.poll(&[obs("t1", Some("kimi-code"), secret)]);
        }
        let reports = watcher.take_pattern_health_reports();
        assert!(!reports.is_empty(), "静止 + 前台 Agent + 零命中必须上报");
        for report in &reports {
            assert_eq!(report.tab_id, "t1");
            assert_eq!(report.agent_id, "kimi-code");
            assert!(matches!(
                report.category,
                PatternCategory::Waiting | PatternCategory::Idle
            ));
            assert_eq!(report.reason_code, PatternHealthReason::StaticUnattributed);
            assert!(report.rows > 0 && report.cols > 0);
            let payload = super::pattern_miss_log_payload(report);
            let wire = payload.to_string();
            assert!(!wire.contains("SECRETVALUE"), "日志不得含屏幕正文: {wire}");
            assert!(!wire.contains("4416"), "日志不得含屏幕正文: {wire}");
            assert!(!wire.contains("unrecognized"), "日志不得含屏幕正文: {wire}");
            assert!(
                !wire.contains("screen_tail"),
                "旧 screen_tail 字段必须删除: {wire}"
            );
            assert!(
                !wire.contains("miss_log_tail"),
                "旧 miss_log_tail 出口必须删除: {wire}"
            );
            let mut keys: Vec<&str> = payload
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                [
                    "agent_id",
                    "category",
                    "cols",
                    "event",
                    "misses",
                    "reason_code",
                    "rows",
                    "tab_id"
                ]
            );
        }
        // 命中后不再上报(同一 streak 只报一次)。
        watcher.poll(&[obs("t1", Some("kimi-code"), secret)]);
        assert!(watcher.take_pattern_health_reports().is_empty());
    }

    #[test]
    fn finalize_ui_status_scrubs_all_string_fields() {
        // 隐私链(2026-09-20 review R1):状态行字符串段(模型名可能来自
        // 用户自定义配置,状态栏文本是终端画面)必须与 excerpt 同口径过
        // scrub —— tripwire,防未来重构绕过 finalize_ui_status 直出未
        // 脱敏文本到前端。model 给 Some 时绑定兜底(or_else)不触发,
        // 不读盘,无需 HOME 隔离。
        let st = super::AgentUiStatus {
            model: Some("card 4111 1111 1111 1111".into()),
            thinking: Some("high".into()),
            permission: Some("auto".into()),
            context_pct: Some(13),
            context_detail: Some("aws AKIAIOSFODNN7EXAMPLE here".into()),
        };
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        let out = super::finalize_ui_status("kimi-code", "t1", st, &registry, ScrubLevel::Strict);
        let dump = format!("{out:?}");
        assert!(!dump.contains("4111"), "model 必须过 scrub: {dump}");
        assert!(
            !dump.contains("AKIAIOSFODNN7EXAMPLE"),
            "context_detail 必须过 scrub: {dump}"
        );
        // 非敏感段原样保留;数值段不经 scrub
        assert_eq!(out.thinking.as_deref(), Some("high"));
        assert_eq!(out.permission.as_deref(), Some("auto"));
        assert_eq!(out.context_pct, Some(13));
    }

    #[test]
    fn finalize_ui_status_model_fallback_is_scrubbed() {
        // v2.3.5 review MINOR-5:模型兜底分支(屏幕 model None → 模型库
        // 绑定兜底)同样过 scrub —— 绑定条目的 model 名来自用户自定义
        // 配置,与屏幕解析值同一隐私口径。绑定兜底要读
        // $HOME/.kaya/model-library.json → HOME_LOCK + HomeGuard 隔离。
        let _lock = crate::HOME_LOCK.lock();
        let home = HomeGuard::new();
        std::fs::create_dir_all(home.tmp.join(".kaya")).unwrap();
        std::fs::write(
            home.tmp.join(".kaya").join("model-library.json"),
            r#"{
                "version": 2,
                "providers": [{
                    "id": "p_ab12cd34",
                    "name": "kimi plan",
                    "openai": { "base_url": "https://api.example.com/v1" },
                    "models": [{ "id": "mdl 4111 1111 1111 1111" }]
                }],
                "bindings": { "kimi-code": { "provider_id": "p_ab12cd34", "model_id": "mdl 4111 1111 1111 1111" } }
            }"#,
        )
        .unwrap();
        let st = super::AgentUiStatus::default();
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::apply_payload(
            &mut registry.lock(),
            &super::TuiInteractionPayload {
                kind: "busy",
                tab_id: "t1".into(),
                agent_id: "kimi-code".into(),
                excerpt: "working".into(),
                options: vec![],
                status: None,
            },
            std::time::SystemTime::now(),
        );
        kaya_core::agents::state_registry::reconcile_observed_instance(
            &registry,
            "t1",
            "kimi-code",
            Some("42:1700000000"),
        );
        let out = super::finalize_ui_status("kimi-code", "t1", st, &registry, ScrubLevel::Strict);
        let model = out.model.as_deref().expect("绑定兜底应补出 model");
        assert!(!model.contains("4111"), "兜底 model 必须过 scrub: {model}");
        // 其余段维持 None(兜底只补模型,不编造其它段)
        assert!(out.thinking.is_none() && out.permission.is_none());
        let facts = &registry.lock()["t1"].coordination_facts;
        assert_eq!(
            facts
                .expected_model
                .as_ref()
                .map(|fact| fact.source.as_str()),
            Some("model_library")
        );
        assert!(facts.actual_model.is_none(), "模型库兜底不得冒充 actual");
    }

    #[test]
    fn finalize_ui_status_hook_state_fallback_fills_only_gaps() {
        // 2026-10-14(agent tune):屏幕解析与模型库绑定都拿不到时,hook
        // 状态文件(~/.kaya/agent-state/)补 model / context_pct;屏幕
        // 解析有值时绝不覆盖。读盘路径 → HOME_LOCK + HomeGuard 隔离。
        let _lock = crate::HOME_LOCK.lock();
        let home = HomeGuard::new();
        let state_dir = home.tmp.join(".kaya").join("agent-state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        std::fs::write(
            state_dir.join("claude-code-sess1.json"),
            format!(
                r#"{{"agent_id":"claude-code","session_id":"sess1","model":"hook-model","context_pct":42,"event":"statusline","ts":{now}}}"#
            ),
        )
        .unwrap();

        // 屏幕解析全空 → hook 状态补上 model 与 context_pct(新鲜,≤15min)
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        let out = super::finalize_ui_status(
            "claude-code",
            "t1",
            super::AgentUiStatus::default(),
            &registry,
            ScrubLevel::Strict,
        );
        assert_eq!(out.model.as_deref(), Some("hook-model"));
        assert_eq!(out.context_pct, Some(42));

        // 屏幕解析有值 → 不被 hook 状态覆盖(未覆盖的字段仍由 hook 补)
        let st = super::AgentUiStatus {
            model: Some("screen-model".into()),
            context_pct: Some(7),
            ..Default::default()
        };
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        let out = super::finalize_ui_status("claude-code", "t1", st, &registry, ScrubLevel::Strict);
        assert_eq!(out.model.as_deref(), Some("screen-model"), "屏幕解析优先");
        assert_eq!(out.context_pct, Some(7), "屏幕解析优先");

        // 部分空缺:model 有屏幕值(不被覆盖),context_pct 空缺(hook 补)
        let st = super::AgentUiStatus {
            model: Some("screen-model".into()),
            ..Default::default()
        };
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        let out = super::finalize_ui_status("claude-code", "t1", st, &registry, ScrubLevel::Strict);
        assert_eq!(out.model.as_deref(), Some("screen-model"));
        assert_eq!(out.context_pct, Some(42), "空缺字段仍由 hook 状态补");
    }

    /// Task 3：context 事实只来自**直接屏幕解析**。merged / hook 兜底值
    /// 可以继续进旧 ui_status，但绝不能写成 actual_context_* 事实，否则
    /// 统一投影会把补出来的值当成屏幕观察。
    #[test]
    fn finalize_ui_status_records_context_facts_only_for_direct_screen_parse() {
        let _lock = crate::HOME_LOCK.lock();
        let home = HomeGuard::new();
        let state_dir = home.tmp.join(".kaya").join("agent-state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        std::fs::write(
            state_dir.join("claude-code-sess1.json"),
            format!(
                r#"{{"agent_id":"claude-code","session_id":"sess1","model":"hook-model","context_pct":42,"event":"statusline","ts":{now}}}"#
            ),
        )
        .unwrap();

        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::apply_payload(
            &mut registry.lock(),
            &super::TuiInteractionPayload {
                kind: "busy",
                tab_id: "t1".into(),
                agent_id: "claude-code".into(),
                excerpt: "working".into(),
                options: vec![],
                status: None,
            },
            std::time::SystemTime::now(),
        );
        kaya_core::agents::state_registry::reconcile_observed_instance(
            &registry,
            "t1",
            "claude-code",
            Some("42:1"),
        );

        // 直接屏幕解析：context 13 / detail 必须落成 actual 事实。
        let st = super::AgentUiStatus {
            context_pct: Some(13),
            context_detail: Some("13k/128k".into()),
            ..Default::default()
        };
        let out = super::finalize_ui_status("claude-code", "t1", st, &registry, ScrubLevel::Strict);
        assert_eq!(out.context_pct, Some(13));
        let facts = registry.lock()["t1"].coordination_facts.clone();
        let pct = facts.actual_context_pct.expect("direct screen context pct");
        assert_eq!(pct.value, 13);
        assert_eq!(pct.source, "screen");
        assert_eq!(
            pct.confidence,
            kaya_core::coordination::model::FactConfidence::Observed
        );
        assert_eq!(pct.generation.as_deref(), Some("42:1"));
        assert!(pct.stale_after.is_some(), "直接屏幕事实必须带 15s 过期时刻");
        let detail = facts
            .actual_context_detail
            .expect("direct screen context detail");
        assert_eq!(detail.value, "13k/128k");
        assert_eq!(detail.source, "screen");

        // 屏幕 context 缺失：hook 兜底把 out.context_pct 补成 42，
        // 但 actual_context_* 必须保持缺失。
        let out = super::finalize_ui_status(
            "claude-code",
            "t1",
            super::AgentUiStatus::default(),
            &registry,
            ScrubLevel::Strict,
        );
        assert_eq!(out.context_pct, Some(42), "hook 兜底仍服务旧消费者");
        let facts = registry.lock()["t1"].coordination_facts.clone();
        assert!(
            facts.actual_context_pct.is_none(),
            "hook / merged 兜底不得写 actual context 事实"
        );
        assert!(facts.actual_context_detail.is_none());
    }

    /// W1：verified 兜底值不变时，事件发射不得刷新事实观察时间；值变化才换新。
    #[test]
    fn finalize_ui_status_preserves_verified_fact_timestamp_until_value_changes() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::apply_payload(
            &mut registry.lock(),
            &super::TuiInteractionPayload {
                kind: "busy",
                tab_id: "t1".into(),
                agent_id: "claude-code".into(),
                excerpt: "working".into(),
                options: vec![],
                status: None,
            },
            std::time::SystemTime::now(),
        );
        kaya_core::agents::state_registry::reconcile_observed_instance(
            &registry,
            "t1",
            "claude-code",
            Some("42:1"),
        );
        let ancient = chrono::DateTime::from_timestamp_millis(1_000_000_000_000).unwrap();
        {
            let mut map = registry.lock();
            let entry = map.get_mut("t1").unwrap();
            entry.verified_runtime_status = Some(super::AgentUiStatus {
                model: Some("verified-model".into()),
                ..Default::default()
            });
            entry.verified_runtime_generation = Some("42:1".into());
            entry.coordination_facts.actual_model = Some(kaya_core::coordination::model::Fact {
                value: "verified-model".into(),
                source: "verified_runtime".into(),
                observed_at: ancient,
                generation: Some("42:1".into()),
                confidence: kaya_core::coordination::model::FactConfidence::Verified,
                stale_after: None,
            });
        }

        // 连续两轮事件发射：verified 兜底值没变 → 不得刷新观察时间。
        for round in 0..2 {
            let out = super::finalize_ui_status(
                "claude-code",
                "t1",
                super::AgentUiStatus::default(),
                &registry,
                ScrubLevel::Strict,
            );
            assert_eq!(out.model.as_deref(), Some("verified-model"));
            let facts = registry.lock()["t1"].coordination_facts.clone();
            assert_eq!(
                facts.actual_model.as_ref().map(|f| f.observed_at),
                Some(ancient),
                "round {round}: verified 值未变时不得刷新事实时间"
            );
            assert_eq!(
                facts.actual_model.as_ref().map(|f| f.source.as_str()),
                Some("verified_runtime")
            );
        }

        // 屏幕值出现（source 变化）→ 新建屏幕事实。
        let out = super::finalize_ui_status(
            "claude-code",
            "t1",
            super::AgentUiStatus {
                model: Some("screen-model".into()),
                ..Default::default()
            },
            &registry,
            ScrubLevel::Strict,
        );
        assert_eq!(out.model.as_deref(), Some("screen-model"));
        let facts = registry.lock()["t1"].coordination_facts.clone();
        assert_eq!(
            facts.actual_model.as_ref().map(|f| f.source.as_str()),
            Some("screen")
        );

        // verified 值真的变化 → 新事实必须换新时间戳。
        assert!(
            kaya_core::agents::state_registry::record_verified_runtime_status(
                &registry,
                "t1",
                "claude-code",
                Some("42:1".to_string()),
                super::AgentUiStatus {
                    model: Some("verified-2".into()),
                    ..Default::default()
                },
            )
        );
        let out = super::finalize_ui_status(
            "claude-code",
            "t1",
            super::AgentUiStatus::default(),
            &registry,
            ScrubLevel::Strict,
        );
        assert_eq!(out.model.as_deref(), Some("verified-2"));
        let facts = registry.lock()["t1"].coordination_facts.clone();
        assert_eq!(
            facts.actual_model.as_ref().map(|f| f.value.as_str()),
            Some("verified-2")
        );
        assert_ne!(
            facts.actual_model.as_ref().map(|f| f.observed_at),
            Some(ancient),
            "verified 值变化必须换新时间戳"
        );
    }

    /// W2：只读快照（agent_status_entries / 冷启动 / remote 读路径）不得
    /// 改写或刷新 coordination facts，包括 verified 兜底事实的观察时间。
    #[test]
    fn agent_status_entries_read_path_preserves_coordination_facts() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::apply_payload(
            &mut registry.lock(),
            &super::TuiInteractionPayload {
                kind: "busy",
                tab_id: "p1".into(),
                agent_id: "claude-code".into(),
                excerpt: "working".into(),
                options: vec![],
                status: None,
            },
            std::time::SystemTime::now(),
        );
        kaya_core::agents::state_registry::reconcile_observed_instance(
            &registry,
            "p1",
            "claude-code",
            Some("42:1"),
        );
        let ancient = chrono::DateTime::from_timestamp_millis(1_000_000_000_000).unwrap();
        {
            let mut map = registry.lock();
            let entry = map.get_mut("p1").unwrap();
            entry.verified_runtime_status = Some(super::AgentUiStatus {
                model: Some("verified-model".into()),
                ..Default::default()
            });
            entry.verified_runtime_generation = Some("42:1".into());
            entry.coordination_facts.actual_model = Some(kaya_core::coordination::model::Fact {
                value: "verified-model".into(),
                source: "verified_runtime".into(),
                observed_at: ancient,
                generation: Some("42:1".into()),
                confidence: kaya_core::coordination::model::FactConfidence::Verified,
                stale_after: None,
            });
        }
        let before = kaya_core::agents::state_registry::entry_snapshot(&registry, "p1")
            .unwrap()
            .coordination_facts
            .clone();

        let catalog = load_catalog();
        let (mut watcher, _) = InteractionWatcher::new(&catalog);
        let observations = vec![TabObservation::from_frame(
            "p1".into(),
            Some("claude-code".into()),
            kaya_core::pty::screen_frame::ScreenFrame::for_test("", 0),
            Some("42:1".into()),
            None,
        )];
        let idle_map = std::collections::HashMap::new();
        let entries = super::agent_status_entries(
            &catalog,
            &mut watcher,
            &observations,
            &idle_map,
            &registry,
            ScrubLevel::Minimal,
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].status.as_ref().and_then(|s| s.model.as_deref()),
            Some("verified-model"),
            "只读快照仍要给出 verified 兜底状态"
        );

        let entry = kaya_core::agents::state_registry::entry_snapshot(&registry, "p1").unwrap();
        assert_eq!(
            entry.coordination_facts, before,
            "只读快照不得改写 coordination facts"
        );
        assert_eq!(
            entry
                .coordination_facts
                .actual_model
                .as_ref()
                .map(|f| f.observed_at),
            Some(ancient),
            "verified 兜底事实的观察时间必须逐字保留"
        );
        assert!(entry.verified_runtime_status.is_some());
    }

    // ---- interaction_idle_now 命令级(2026-08-21,review R4)----
    // 既有 update_idle_store 是纯函数单测;这条补「store → 命令 body →
    // payload」全链:State 注入(mock_app manage + from_state)+ excerpt
    // 过 scrub(与 waiting_now 同一 scrub_text 管道)+ app_log 副作用。
    // 照 pty_tauri round_89_tests 模式隔离 HOME:命令里的 append_line
    // 写 $HOME/.kaya/app_log,不落真实 ~/.kaya;并行测试共享 HOME_LOCK。

    use kaya_core::llm::conversation::ConversationStore;
    use kaya_core::llm::policy::PolicyContext;
    use kaya_core::llm::scrub::ScrubLevel;
    use kaya_core::llm::search_config::SearchProvidersConfig;
    use kaya_core::llm::state::LLMState;
    use kaya_core::llm::tool_registry::ToolRegistry;
    use tauri::Manager as _; // app.state::<T>()

    struct HomeGuard {
        previous: Option<String>,
        // Windows 上 get_home_dir 是 USERPROFILE 优先,单钉 HOME 在 Windows
        // runner 是 no-op——双钉(2026-08-25)。
        previous_userprofile: Option<String>,
        tmp: std::path::PathBuf,
    }

    impl HomeGuard {
        fn new() -> Self {
            let tmp = std::env::temp_dir().join(format!("kaya-idle-now-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&tmp).unwrap();
            let previous = std::env::var("HOME").ok();
            // SAFETY:Drop 恢复;并行测试用互斥 HOME_LOCK + 独立 tempdir。
            std::env::set_var("HOME", &tmp);
            let previous_userprofile = std::env::var("USERPROFILE").ok();
            std::env::set_var("USERPROFILE", &tmp);
            Self {
                previous,
                previous_userprofile,
                tmp,
            }
        }

        fn home(&self) -> &str {
            self.tmp.to_str().expect("tempdir path is utf-8")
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

    /// 最小 LLMState:interaction_idle_now 只读 scrub_level,其余字段给
    /// 空默认即可。scrub_level 置 Strict(最激进)——锁「idle 回填的
    /// excerpt 出命令前必过 scrub」这条隐私链。home 复用 HomeGuard 的
    /// tempdir(测试期间目录存活,字段语义自洽)。
    fn test_llm_state(home: &str) -> LLMState {
        LLMState::new(
            ConversationStore::default(),
            ToolRegistry::default(),
            Arc::new(tokio::sync::Mutex::new(ScrubLevel::Strict)),
            format!("{home}/.kaya"),
            home.to_string(),
            Arc::new(parking_lot::RwLock::new(SearchProvidersConfig::default())),
            None,
            PolicyContext {
                home: home.to_string(),
                cwd: home.to_string(),
                trusted_root: format!("{home}/.kaya"),
                restrict_sensitive_reads: false,
            },
            home.to_string(),
            "zsh".into(),
            30,
            0,
            Arc::new(std::collections::HashMap::new()),
            TerminalHistoryStore::default(),
            TerminalWriterStore::default(),
            ControlGrantStore::default(),
            kaya_core::llm::config_edit_grants::ConfigEditGrantStore::default(),
        )
    }

    fn idle_now_app(
        store: InteractionIdleStore,
        home: &str,
    ) -> tauri::App<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .manage(store)
            .manage(test_llm_state(home))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("build mock app")
    }

    fn idle_entry(excerpt: &str) -> IdleEntry {
        IdleEntry {
            agent_id: "kimi-code".into(),
            excerpt: excerpt.into(),
            missing_rounds: 0,
        }
    }

    // 测试里的 HOME_LOCK 是 std::sync::Mutex,而 interaction_idle_now 是
    // async —— 锁跨 await 持有触发 clippy::await_holding_lock。这里是有意
    // 持有:锁只做「串行化改 HOME 的测试」,await 期间其它 HOME 测试在
    // 等锁而非死锁(std Mutex 不会自我重入,await 点不拿同锁);agent.rs
    // 的同样场景用同款 allow(2026-08-17)。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn interaction_idle_now_returns_idle_payloads_from_store() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let store: InteractionIdleStore = Default::default();
        store
            .lock()
            .unwrap()
            .insert("tab-1".into(), idle_entry("│ > │"));
        let app = idle_now_app(store, _home.home());
        let payloads =
            interaction_idle_now(app.state::<InteractionIdleStore>(), app.state::<LLMState>())
                .await
                .expect("interaction_idle_now");
        assert_eq!(payloads.len(), 1);
        let p = &payloads[0];
        assert_eq!(p.kind, "idle");
        assert_eq!(p.tab_id, "tab-1");
        assert_eq!(p.agent_id, "kimi-code");
        assert_eq!(p.excerpt, "│ > │");
        assert!(p.options.is_empty(), "idle payload 不带菜单选项");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn interaction_idle_now_empty_store_returns_empty() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let app = idle_now_app(InteractionIdleStore::default(), _home.home());
        let payloads =
            interaction_idle_now(app.state::<InteractionIdleStore>(), app.state::<LLMState>())
                .await
                .expect("interaction_idle_now");
        assert!(payloads.is_empty());
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn interaction_idle_now_excerpt_is_scrubbed() {
        // 隐私链:store 里存的是原始 excerpt(未 scrub),出命令必须过
        // scrub_text —— Strict 下信用卡必脱敏(与 waiting_now 同管道)。
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let store: InteractionIdleStore = Default::default();
        store
            .lock()
            .unwrap()
            .insert("tab-1".into(), idle_entry("context 4111 1111 1111 1111"));
        let app = idle_now_app(store, _home.home());
        let payloads =
            interaction_idle_now(app.state::<InteractionIdleStore>(), app.state::<LLMState>())
                .await
                .expect("interaction_idle_now");
        assert_eq!(payloads.len(), 1);
        assert!(
            !payloads[0].excerpt.contains("4111"),
            "idle 回填的 excerpt 必须过 scrub: {}",
            payloads[0].excerpt
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn interaction_idle_now_excerpt_always_strict_regardless_of_user_level() {
        // P7(2026-10-08):被动采集的屏幕 excerpt 不受用户输出档位降级 ——
        // 即便 LLMState.scrub_level 被调成 Minimal(用户可选最弱档),
        // 信用卡(Tier 2 PII,只在 Strict 跑)也必须脱敏。锁「watcher
        // 出口恒 Strict」。
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let store: InteractionIdleStore = Default::default();
        store
            .lock()
            .unwrap()
            .insert("tab-1".into(), idle_entry("card 4111 1111 1111 1111"));
        let app = idle_now_app(store, _home.home());
        *app.state::<LLMState>().scrub_level.lock().await = ScrubLevel::Minimal;
        let payloads =
            interaction_idle_now(app.state::<InteractionIdleStore>(), app.state::<LLMState>())
                .await
                .expect("interaction_idle_now");
        assert_eq!(payloads.len(), 1);
        assert!(
            !payloads[0].excerpt.contains("4111"),
            "用户档位 Minimal 下 excerpt 仍须恒 Strict 脱敏: {}",
            payloads[0].excerpt
        );
    }

    // ---- 运行中 agent 状态栏快照(2026-09-14,spec §6.2 task-1)----

    #[test]
    fn agent_status_entries_maps_three_states() {
        // catalog 构造沿用同文件既有测试(load_catalog;brief 的
        // load_catalog_from(include_str!(...)) 形态在 src-tauri 不存在)。
        // ScrubLevel 无 Off 变体,取最温和的 Minimal —— 无 secret 的
        // excerpt 原样透传,与 brief 断言口径一致。
        // HOME 隔离(v2.3.5 review MAJOR-2):status 出口在屏幕解析 None
        // 时也走 finalize 的模型库绑定兜底,会读 $HOME/.kaya/
        // model-library.json —— 钉 tempdir 防读真实库导致断言漂移。
        let _lock = crate::HOME_LOCK.lock();
        let home = HomeGuard::new();
        // codex(p3)绑定条目:屏幕解析 None 时快照状态行由绑定兜底供给
        std::fs::create_dir_all(home.tmp.join(".kaya")).unwrap();
        std::fs::write(
            home.tmp.join(".kaya").join("model-library.json"),
            r#"{
                "version": 2,
                "providers": [{
                    "id": "p_ab12cd34",
                    "name": "codex plan",
                    "openai": { "base_url": "https://api.example.com/v1" },
                    "models": [{ "id": "gpt-x" }]
                }],
                "bindings": { "codex": { "provider_id": "p_ab12cd34", "model_id": "gpt-x" } }
            }"#,
        )
        .unwrap();
        let catalog = load_catalog();
        let (mut watcher, _) = InteractionWatcher::new(&catalog);
        let observations = vec![
            // waiting:kimi-code 审批画面前缀命中 interaction_patterns
            TabObservation::from_frame(
                "p1".into(),
                Some("kimi-code".into()),
                kaya_core::pty::screen_frame::ScreenFrame::for_test(
                    "…\n Run this command?\n  1. Yes\n  2. No\n",
                    0,
                ),
                None,
                None,
            ),
            // idle:在 idle_map 里
            TabObservation::from_frame(
                "p2".into(),
                Some("claude-code".into()),
                kaya_core::pty::screen_frame::ScreenFrame::for_test("…\n❯ \n", 0),
                None,
                None,
            ),
            // running:有 agent 但既不 waiting 也不在 idle_map
            TabObservation::from_frame(
                "p3".into(),
                Some("codex".into()),
                kaya_core::pty::screen_frame::ScreenFrame::for_test("working…\n", 0),
                None,
                None,
            ),
            // 无 agent:不出现于结果
            TabObservation::from_frame(
                "p4".into(),
                None,
                kaya_core::pty::screen_frame::ScreenFrame::for_test("$ \n", 0),
                None,
                None,
            ),
            // running + kimi 2.x footer:屏幕解析直出状态行(2026-09-20
            // 状态段进快照的钉死,v2.3.5 review MINOR-5)
            TabObservation::from_frame(
                "p5".into(),
                Some("kimi-code".into()),
                kaya_core::pty::screen_frame::ScreenFrame::for_test(
                    " K3 thinking: high  /p\n context: 3%",
                    0,
                ),
                None,
                None,
            ),
        ];
        let mut idle_map = std::collections::HashMap::new();
        idle_map.insert(
            "p2".to_string(),
            IdleEntry {
                agent_id: "claude-code".into(),
                excerpt: "done excerpt".into(),
                missing_rounds: 0,
            },
        );
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        let entries = super::agent_status_entries(
            &catalog,
            &mut watcher,
            &observations,
            &idle_map,
            &registry,
            ScrubLevel::Minimal,
        );
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].state, "waiting");
        assert!(
            entries[0].options.iter().any(|o| o.key == "1"),
            "waiting 带菜单选项"
        );
        // p1:屏幕解析不出任何字段且无绑定 → status None(wire 整键不序列化)
        assert!(entries[0].status.is_none());
        assert_eq!(entries[1].state, "idle");
        assert_eq!(entries[1].excerpt, "done excerpt");
        assert!(entries[1].status.is_none());
        assert_eq!(entries[2].state, "running");
        // 2026-09-17:running 条目也携带画面摘要(侧栏「正在做什么」概况),
        // 不再恒空。
        assert!(
            entries[2].excerpt.contains("working"),
            "running 应带画面摘要: {:?}",
            entries[2].excerpt
        );
        assert!(entries[2].options.is_empty());
        // p3(MAJOR-2):屏幕解析 None,模型段由模型库绑定兜底补齐
        let st = entries[2].status.as_ref().expect("绑定兜底应产出 status");
        assert_eq!(st.model.as_deref(), Some("gpt-x"));
        assert!(st.thinking.is_none() && st.permission.is_none());
        // p5:kimi footer 屏幕解析直出(裸 thinking 无档位的 manual 兜底
        // 不在此帧 —— 这帧带 `thinking: high`)
        let st = entries[3]
            .status
            .as_ref()
            .expect("kimi footer 应解析出 status");
        assert_eq!(st.model.as_deref(), Some("K3"));
        assert_eq!(st.thinking.as_deref(), Some("high"));
        assert_eq!(st.permission.as_deref(), Some("manual"));
        assert_eq!(st.context_pct, Some(3));
    }

    // ---- 快照命令注册表读路径(2026-09-23,v2.4.0 P1 task-2)----

    #[test]
    fn snapshot_reads_registry_without_resample() {
        // 注册表有一条 waiting 记录时,snapshot 直接从注册表出结果,
        // 即使 history/writers 全空(旧实现会重采出空 Vec)。
        // HOME 隔离:display_name 解析走 load_catalog(读 ~/.kaya/agents.d
        // 覆盖),钉 tempdir 防用户机器上的自定义条目让断言漂移。
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::seed(
            &registry,
            "t1",
            "kimi-code",
            kaya_core::agents::state_registry::AgentRunState::Waiting,
            "等确认".into(),
            Vec::new(),
            None,
        );
        let entries = super::agent_status_entries_from_registry(&registry);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].state, "waiting");
        assert_eq!(entries[0].excerpt, "等确认");
    }

    #[test]
    fn snapshot_skips_exited_and_maps_busy_to_running() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::seed(
            &registry,
            "t1",
            "kimi-code",
            kaya_core::agents::state_registry::AgentRunState::Busy,
            "干活".into(),
            Vec::new(),
            None,
        );
        kaya_core::agents::state_registry::seed(
            &registry,
            "t2",
            "codex",
            kaya_core::agents::state_registry::AgentRunState::Exited,
            String::new(),
            Vec::new(),
            None,
        );
        let entries = super::agent_status_entries_from_registry(&registry);
        assert_eq!(entries.len(), 1); // exited 不出现(与旧「不在观察中即不出现」语义一致)
        assert_eq!(entries[0].state, "running"); // busy → 三态 wire 的 "running"
    }

    // ---- 模型库变更自愈(2026-09-24,发版评审 I-1)----
    // v2.4.0 起快照纯读注册表,注册表 ui_status 是事件发出那一刻 finalize
    // 的;屏幕解析恒 None 的 agent(claude-code 默认模式)模型段只能来自
    // 当时的绑定兜底,重新绑定后必须经 watcher 哨兵重发 status_update
    // 自愈,否则无限期显示旧模型。

    const HEAL_LIB: &str = r#"{
        "version": 2,
        "providers": [{
            "id": "p_ab12cd34",
            "name": "claude plan",
            "anthropic": { "base_url": "https://api.example.com" },
            "models": [{ "id": "claude-old", "protocols": ["anthropic"] }]
        }],
        "bindings": { "claude-code": { "provider_id": "p_ab12cd34", "model_id": "claude-old" } }
    }"#;

    /// 改写库文件并等 mtime 前进(粗粒度 mtime 文件系统上连写可能拿到
    /// 同一时间戳,与 agent_model_sync 的 mtime 缓存测试同模式)。
    fn rewrite_library_advancing_mtime(home: &HomeGuard, content: &str) {
        let path = std::path::Path::new(home.home())
            .join(".kaya")
            .join("model-library.json");
        let before = std::fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok());
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            std::fs::write(&path, content).unwrap();
            let after = std::fs::metadata(&path).unwrap().modified().unwrap();
            if Some(after) != before {
                return;
            }
        }
        panic!("fixture: mtime 必须可分辨");
    }

    #[test]
    fn library_change_heals_fallback_model_and_snapshot_reflects_new_value() {
        let _lock = crate::HOME_LOCK.lock();
        let home = HomeGuard::new();
        std::fs::create_dir_all(home.tmp.join(".kaya")).unwrap();
        std::fs::write(home.tmp.join(".kaya").join("model-library.json"), HEAL_LIB).unwrap();

        let catalog = load_catalog();
        let (watcher, _) = InteractionWatcher::new(&catalog);
        // claude-code 默认模式:无 ⏵⏵ 状态行,屏幕解析恒 None
        let observations = vec![obs("t1", Some("claude-code"), "…\n❯ \n")];
        // 注册表已有旧绑定下 finalize 的兜底模型(等价于既有 fallback
        // 补发 / 冷启动播种写入的值)
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::seed(
            &registry,
            "t1",
            "claude-code",
            kaya_core::agents::state_registry::AgentRunState::Running,
            String::new(),
            Vec::new(),
            Some(super::finalize_ui_status(
                "claude-code",
                "t1",
                super::AgentUiStatus::default(),
                &registry,
                ScrubLevel::Strict,
            )),
        );
        assert_eq!(
            registry.lock()["t1"]
                .ui_status
                .as_ref()
                .unwrap()
                .model
                .as_deref(),
            Some("claude-old")
        );

        // 库未变:值不变不重发
        let mut dedup = std::collections::HashSet::new();
        let out = super::heal_fallback_statuses_on_library_change(
            &watcher,
            &observations,
            &registry,
            &mut dedup,
            ScrubLevel::Strict,
        );
        assert!(out.is_empty(), "库值未变不应重发");

        // 模拟绑定变更:mtime 前进 + 内容换成新模型
        rewrite_library_advancing_mtime(&home, &HEAL_LIB.replace("claude-old", "claude-new"));
        let out = super::heal_fallback_statuses_on_library_change(
            &watcher,
            &observations,
            &registry,
            &mut dedup,
            ScrubLevel::Strict,
        );
        assert_eq!(out.len(), 1, "库变更必须重发 status_update");
        assert_eq!(out[0].kind, "status_update");
        assert_eq!(out[0].tab_id, "t1");
        assert_eq!(
            out[0].status.as_ref().unwrap().model.as_deref(),
            Some("claude-new")
        );
        // 去重表已标记:既有 fallback 补发块同轮不会重复发
        assert!(dedup.contains(&("t1".to_string(), "claude-code".to_string())));
        // 事件落注册表(RegistrySink 同款 apply 路径)后,快照读路径反映新值
        {
            let mut map = registry.lock();
            kaya_core::agents::state_registry::apply_payload(
                &mut map,
                &out[0],
                std::time::SystemTime::now(),
            );
        }
        let entries = super::agent_status_entries_from_registry(&registry);
        assert_eq!(
            entries[0].status.as_ref().unwrap().model.as_deref(),
            Some("claude-new"),
            "重拉快照必须读到新绑定模型"
        );
    }

    #[test]
    fn library_change_skips_screen_model_tabs() {
        // 屏幕自带模型段的 agent(kimi-code footer)与绑定无关,库变更
        // 不应重发(值不变本来就不会发的既有语义)。
        let _lock = crate::HOME_LOCK.lock();
        let home = HomeGuard::new();
        std::fs::create_dir_all(home.tmp.join(".kaya")).unwrap();
        std::fs::write(home.tmp.join(".kaya").join("model-library.json"), HEAL_LIB).unwrap();

        let catalog = load_catalog();
        let (watcher, _) = InteractionWatcher::new(&catalog);
        // kimi-code 2.x goal 运行态 footer:模型段 K3 可解析
        let tail = "│ > │\n Never Ask  [goal ● ACTIVE · 3m · 1 turn]  K3 thinking: high";
        let observations = vec![obs("t1", Some("kimi-code"), tail)];
        let parsed = watcher
            .parse_ui_status(
                "kimi-code",
                &kaya_core::pty::screen_frame::ScreenFrame::for_test(tail, 0),
            )
            .expect("fixture: kimi footer 应解析出 status");
        assert_eq!(parsed.model.as_deref(), Some("K3"));
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::seed(
            &registry,
            "t1",
            "kimi-code",
            kaya_core::agents::state_registry::AgentRunState::Busy,
            "干活".into(),
            Vec::new(),
            Some(super::finalize_ui_status(
                "kimi-code",
                "t1",
                parsed,
                &registry,
                ScrubLevel::Strict,
            )),
        );
        let mut dedup = std::collections::HashSet::new();
        rewrite_library_advancing_mtime(&home, &HEAL_LIB.replace("claude-old", "claude-new"));
        let out = super::heal_fallback_statuses_on_library_change(
            &watcher,
            &observations,
            &registry,
            &mut dedup,
            ScrubLevel::Strict,
        );
        assert!(out.is_empty(), "屏幕自带模型段不应重发");
    }

    #[test]
    fn library_change_unbind_emits_empty_status_and_registry_clears() {
        // 解绑 / 删条目:新兜底为空 —— 重发空 status 清掉卡片模型段;
        // 注册表把空 status 规整为 None(快照 wire 整键不序列化)。
        let _lock = crate::HOME_LOCK.lock();
        let home = HomeGuard::new();
        std::fs::create_dir_all(home.tmp.join(".kaya")).unwrap();
        std::fs::write(home.tmp.join(".kaya").join("model-library.json"), HEAL_LIB).unwrap();

        let catalog = load_catalog();
        let (watcher, _) = InteractionWatcher::new(&catalog);
        let observations = vec![obs("t1", Some("claude-code"), "…\n❯ \n")];
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::seed(
            &registry,
            "t1",
            "claude-code",
            kaya_core::agents::state_registry::AgentRunState::Running,
            String::new(),
            Vec::new(),
            Some(super::finalize_ui_status(
                "claude-code",
                "t1",
                super::AgentUiStatus::default(),
                &registry,
                ScrubLevel::Strict,
            )),
        );
        assert!(registry.lock()["t1"].ui_status.is_some());

        // 解绑:库内容不变但 bindings 清空
        rewrite_library_advancing_mtime(
            &home,
            &HEAL_LIB.replace(
                r#"{ "claude-code": { "provider_id": "p_ab12cd34", "model_id": "claude-old" } }"#,
                "{}",
            ),
        );
        let mut dedup = std::collections::HashSet::new();
        let out = super::heal_fallback_statuses_on_library_change(
            &watcher,
            &observations,
            &registry,
            &mut dedup,
            ScrubLevel::Strict,
        );
        assert_eq!(out.len(), 1, "解绑后必须重发一次清零 status_update");
        assert_eq!(
            out[0].status,
            Some(super::AgentUiStatus::default()),
            "清零语义 = 空 status"
        );
        {
            let mut map = registry.lock();
            kaya_core::agents::state_registry::apply_payload(
                &mut map,
                &out[0],
                std::time::SystemTime::now(),
            );
        }
        assert!(
            registry.lock()["t1"].ui_status.is_none(),
            "空 status 落注册表必须规整为 None"
        );
        let entries = super::agent_status_entries_from_registry(&registry);
        assert!(entries[0].status.is_none(), "快照不再携带陈旧模型段");
    }

    /// Task 4(2026-11-23 spec §9):当前帧状态栏解析落空、heal 走 watcher
    /// 保留的 last_status 时,保留值只是**陈旧显示事实** —— 显示合并可
    /// 以沿用(卡片不闪空),但 actual_* 屏幕事实的观察时间绝不得被刷新
    /// (陈旧显示值变新鲜证据);expected_model(新绑定声明)照常更新。
    #[test]
    fn library_change_heal_with_retained_status_does_not_refresh_stale_facts() {
        let _lock = crate::HOME_LOCK.lock();
        let home = HomeGuard::new();
        std::fs::create_dir_all(home.tmp.join(".kaya")).unwrap();
        std::fs::write(home.tmp.join(".kaya").join("model-library.json"), HEAL_LIB).unwrap();

        let catalog = load_catalog();
        let (mut watcher, _) = InteractionWatcher::new(&catalog);
        // claude-code footer 只有权限段(模型 / thinking / context 默认不上屏)。
        let with_footer = "…\n❯ \n⏵⏵ auto mode on (shift+tab to cycle)";
        let parsed = watcher
            .parse_ui_status(
                "claude-code",
                &kaya_core::pty::screen_frame::ScreenFrame::for_test(with_footer, 0),
            )
            .expect("claude 权限 footer 应解析");
        assert_eq!(parsed.permission.as_deref(), Some("auto"));
        assert!(parsed.model.is_none(), "夹具:权限段无模型");
        // poll 一轮让 watcher 保留 last_status —— 后续帧解析落空时
        // heal 走 retained 值路径。
        let _ = watcher.poll(&[obs("t1", Some("claude-code"), with_footer)]);
        assert!(watcher.has_retained_status("t1"));

        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::seed(
            &registry,
            "t1",
            "claude-code",
            kaya_core::agents::state_registry::AgentRunState::Running,
            String::new(),
            Vec::new(),
            None,
        );
        // 条目就位后再 finalize:actual_permission(screen 来源)事实落表。
        super::finalize_ui_status("claude-code", "t1", parsed, &registry, ScrubLevel::Strict);
        // 把权限事实种成「已过期」(60s 前观察、15s TTL 已过):刷新的话
        // 观察时间必然偏离这个旧时刻。
        let stale_at = chrono::Utc::now() - chrono::Duration::seconds(60);
        {
            let mut map = registry.lock();
            let facts = &mut map.get_mut("t1").unwrap().coordination_facts;
            let mut permission_fact = facts
                .actual_permission
                .clone()
                .expect("seeded permission fact");
            permission_fact.observed_at = stale_at;
            permission_fact.stale_after = Some(stale_at + chrono::Duration::seconds(15));
            facts.actual_permission = Some(permission_fact);
        }

        // 当前帧 footer 滚出屏幕(解析落空)→ 库变更触发 heal。
        let observations = vec![obs("t1", Some("claude-code"), "…\n❯ \n")];
        rewrite_library_advancing_mtime(&home, &HEAL_LIB.replace("claude-old", "claude-new"));
        let mut dedup = std::collections::HashSet::new();
        let out = super::heal_fallback_statuses_on_library_change(
            &watcher,
            &observations,
            &registry,
            &mut dedup,
            ScrubLevel::Strict,
        );
        assert_eq!(out.len(), 1, "绑定变更必须重发 status_update");
        let status = out[0].status.as_ref().expect("heal 事件带状态");
        assert_eq!(status.model.as_deref(), Some("claude-new"));
        assert_eq!(
            status.permission.as_deref(),
            Some("auto"),
            "显示合并沿用保留的陈旧权限段(卡片不闪空)"
        );

        // 事实层:actual_permission 是 60s 前的陈旧事实,观察时间 / 过期
        // 时刻必须原样保留 —— 投影据此标 Stale,不得被 heal 洗成新鲜。
        let facts = &registry.lock()["t1"].coordination_facts;
        let permission = facts
            .actual_permission
            .as_ref()
            .expect("权限事实不得被清除");
        assert_eq!(permission.value, "auto");
        assert_eq!(
            permission.observed_at, stale_at,
            "陈旧保留值不得借 heal 刷新观察时间"
        );
        assert_eq!(
            permission.stale_after,
            Some(stale_at + chrono::Duration::seconds(15))
        );
        assert_eq!(
            facts
                .expected_model
                .as_ref()
                .map(|fact| fact.value.as_str()),
            Some("claude-new"),
            "新绑定声明照常更新"
        );
    }

    /// Task 4 review:快照一致性 —— heal 保留 actual_* 所用的既有事实
    /// 必须与 facts 来自**同一次**注册表快照(FinalizedStatus 带出,
    /// 不得二次加锁重读)。本用例在 heal 前混入一次 verified 写
    /// (actual_model = verified 来源),heal 后 actual_* 五个字段必须与
    /// heal 前**逐字一致**(不重盖章、不丢失、None 不覆盖 Some),只有
    /// expected_model(新绑定声明)变化。
    #[test]
    fn library_change_heal_keeps_existing_facts_verbatim_from_one_snapshot() {
        let _lock = crate::HOME_LOCK.lock();
        let home = HomeGuard::new();
        std::fs::create_dir_all(home.tmp.join(".kaya")).unwrap();
        std::fs::write(home.tmp.join(".kaya").join("model-library.json"), HEAL_LIB).unwrap();

        let catalog = load_catalog();
        let (mut watcher, _) = InteractionWatcher::new(&catalog);
        let with_footer = "…\n❯ \n⏵⏵ auto mode on (shift+tab to cycle)";
        let parsed = watcher
            .parse_ui_status(
                "claude-code",
                &kaya_core::pty::screen_frame::ScreenFrame::for_test(with_footer, 0),
            )
            .expect("claude 权限 footer 应解析");
        let _ = watcher.poll(&[obs("t1", Some("claude-code"), with_footer)]);

        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::seed(
            &registry,
            "t1",
            "claude-code",
            kaya_core::agents::state_registry::AgentRunState::Running,
            String::new(),
            Vec::new(),
            None,
        );
        super::finalize_ui_status("claude-code", "t1", parsed, &registry, ScrubLevel::Strict);
        // heal 前的「并发」verified 写:actual_model 变为 verified 来源,
        // 与 retained 屏幕权限事实共存于同一事实集。
        assert!(
            kaya_core::agents::state_registry::record_verified_runtime_status(
                &registry,
                "t1",
                "claude-code",
                None,
                super::AgentUiStatus {
                    model: Some("verified-model".into()),
                    ..Default::default()
                },
            )
        );
        let before = registry.lock()["t1"].coordination_facts.clone();
        assert!(
            before.actual_model.is_some(),
            "verified 写必须落 actual_model"
        );
        assert!(
            before.actual_permission.is_some(),
            "屏幕权限事实必须在场(快照带出对象)"
        );

        // 当前帧解析落空 → heal 走 retained 保留值。
        let observations = vec![obs("t1", Some("claude-code"), "…\n❯ \n")];
        rewrite_library_advancing_mtime(&home, &HEAL_LIB.replace("claude-old", "claude-new"));
        let mut dedup = std::collections::HashSet::new();
        let out = super::heal_fallback_statuses_on_library_change(
            &watcher,
            &observations,
            &registry,
            &mut dedup,
            ScrubLevel::Strict,
        );
        assert_eq!(out.len(), 1, "绑定变更必须重发 status_update");

        let after = &registry.lock()["t1"].coordination_facts;
        assert_eq!(
            after.actual_model, before.actual_model,
            "verified 写的 actual_model 必须逐字保留(不重盖章、不丢失)"
        );
        assert_eq!(after.actual_thinking, before.actual_thinking);
        assert_eq!(
            after.actual_permission, before.actual_permission,
            "屏幕权限事实必须逐字保留(None 不得覆盖 Some)"
        );
        assert_eq!(after.actual_context_pct, before.actual_context_pct);
        assert_eq!(after.actual_context_detail, before.actual_context_detail);
        assert_eq!(
            after
                .expected_model
                .as_ref()
                .map(|fact| fact.value.as_str()),
            Some("claude-new"),
            "只有新绑定声明更新"
        );
    }

    // ---- watcher 事件出口 sink(2026-09-15,任务 0-D)----

    #[tokio::test]
    async fn status_sinks_fail_silently_in_mock_env() {
        // mock 环境(未 manage ChannelState、无事件 listener):两个 sink
        // 的 emit 都静默丢弃不 panic —— 与旧「app.emit 失败静默 /
        // try_state None 跳过通知」同款边界。
        use kaya_core::pty::status_sink::AgentStatusSink as _;
        let app = tauri::test::mock_app();
        let payload = super::TuiInteractionPayload {
            kind: "waiting",
            tab_id: "t1".into(),
            agent_id: "kimi-code".into(),
            excerpt: "x".into(),
            options: Vec::new(),
            status: None,
        };
        let emit_sink = super::TauriEmitSink {
            app: app.handle().clone(),
        };
        emit_sink.emit(&payload);
        let notify_sink = super::ImNotifySink::new(app.handle());
        notify_sink.emit(&payload);
        // 队列转交是异步的,让出调度让处理 task 收走这条 view(内部
        // try_state None 直接丢弃,不悬挂)。
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn coordination_postpoll_wakes_full_journal_even_when_ui_queue_is_full() {
        use kaya_core::agents::state_registry::{
            begin_safety_observation_capture, entry_snapshot, new_agent_state_registry,
            reconcile_observed_instance, seed, AgentRunState, RegistrySink,
        };
        use kaya_core::pty::status_sink::AgentStatusSink;
        let directory = tempfile::tempdir().unwrap();
        let (engine, actor) = kaya_core::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite"),
            "device".into(),
        )
        .unwrap();
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "claude-code",
            AgentRunState::Busy,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane", "claude-code", Some("42:1"));
        engine.sync_observed_registry(&registry).await.unwrap();
        let ready = Arc::new(tokio::sync::Notify::new());
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let sink = super::CoordinationStatusSink {
            journal_ready: ready.clone(),
            inner: Arc::new(RegistrySink::new(registry.clone())),
            sender,
            device_id: "device".into(),
            registry: registry.clone(),
            observations: Default::default(),
            semantic_edges: Default::default(),
        };
        // 占满原UI观察通道；新的安全样本不能只依赖最后一条publish/边沿。
        sink.emit(&super::TuiInteractionPayload {
            kind: "status_update",
            tab_id: "pane".into(),
            agent_id: "claude-code".into(),
            excerpt: String::new(),
            options: vec![],
            status: None,
        });
        let mut watcher = kaya_core::pty::interaction_watch::InteractionWatcher::new(
            &kaya_core::agents::catalog::load_catalog_from(None),
        )
        .0;
        for text in ["independent first frame", "restored second frame"] {
            let ticket = begin_safety_observation_capture(&registry, "pane");
            let mut grid = kaya_core::pty::screen::ScreenGrid::new(24, 100);
            grid.feed(text.as_bytes());
            let at = std::time::Instant::now();
            let hash = grid
                .input_snapshot()
                .observation_fingerprint(grid.resize_generation());
            // 帧与观察同帧(夹具也不双作者:正文与代际一次渲染)。
            let frame = grid.observation_frame(at);
            let observation = kaya_core::pty::interaction_watch::TabObservation::from_frame(
                "pane".into(),
                Some("claude-code".into()),
                frame,
                Some("42:1".into()),
                None,
            );
            let events = watcher.poll(std::slice::from_ref(&observation));
            assert!(!events.iter().any(|event| matches!(
                event,
                kaya_core::pty::interaction_watch::InteractionEvent::Busy { .. }
            )));
            ticket.publish(&observation, Some(at), Some(hash), &watcher);
            sink.on_polled_observations(std::slice::from_ref(&observation), &watcher);
        }
        let history = entry_snapshot(&registry, "pane")
            .unwrap()
            .cancellation_history;
        assert_eq!(history.observations().len(), 2);
        tokio::time::timeout(std::time::Duration::from_secs(1), ready.notified())
            .await
            .unwrap();
        engine.sync_observed_registry(&registry).await.unwrap();
        assert!(
            history.observations().is_empty(),
            "同一次原journal同步消费中间帧和最后帧"
        );
        assert_eq!(engine.execution().held_claims().await.unwrap().len(), 1);
        receiver.try_recv().unwrap();
        assert!(receiver.try_recv().is_err(), "posthook不伪造新UI事件");
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn coordination_busy_queue_preserves_original_capture_or_missing_proof() {
        use kaya_core::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, record_observation_frame, seed,
            AgentRunState, RegistrySink,
        };
        use kaya_core::pty::status_sink::AgentStatusSink as _;

        for captured_at in [
            Some(std::time::Instant::now() - std::time::Duration::from_secs(1)),
            None,
        ] {
            let registry = new_agent_state_registry();
            seed(
                &registry,
                "pane-1",
                "kimi-code",
                AgentRunState::Idle,
                String::new(),
                vec![],
                None,
            );
            reconcile_observed_instance(&registry, "pane-1", "kimi-code", Some("42:1700000000"));
            let original_frame = captured_at.map(|_| "original-frame".to_owned());
            record_observation_frame(
                &registry,
                "pane-1",
                "kimi-code",
                Some("42:1700000000"),
                captured_at,
                original_frame.clone(),
            );
            let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
            let sink = super::CoordinationStatusSink {
                journal_ready: Arc::new(tokio::sync::Notify::new()),
                inner: std::sync::Arc::new(RegistrySink::new(registry.clone())),
                sender,
                device_id: "device-a".into(),
                registry,
                observations: std::sync::Arc::new(parking_lot::Mutex::new(
                    std::collections::HashMap::from([(
                        "pane-1".into(),
                        super::ObservationIdentity {
                            // 不能用稍后发布时的时间替代真正的原帧采样证据。
                            captured_at: Some(std::time::Instant::now()),
                            frame_fingerprint: Some("publish-later-frame".into()),
                            agent_id: Some("kimi-code".into()),
                            generation: Some("42:1700000000".into()),
                        },
                    )]),
                )),
                semantic_edges: Default::default(),
            };
            sink.emit(&super::TuiInteractionPayload {
                kind: "busy",
                tab_id: "pane-1".into(),
                agent_id: "kimi-code".into(),
                excerpt: String::new(),
                options: vec![],
                status: None,
            });
            let (observation, _) = receiver.recv().await.unwrap();
            assert!(observation.observed_busy);
            assert_eq!(observation.captured_at, captured_at);
            assert_eq!(observation.frame_fingerprint, original_frame);
            assert!(observation.history_token.is_some());
        }
    }

    #[tokio::test]
    async fn coordination_progress_only_uses_native_busy_to_idle_edges() {
        use kaya_core::pty::status_sink::AgentStatusSink as _;
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        let payload = |kind| super::TuiInteractionPayload {
            kind,
            tab_id: "pane-1".into(),
            agent_id: "kimi-code".into(),
            excerpt: "spinner text is not task semantics".into(),
            options: vec![],
            status: None,
        };
        kaya_core::agents::state_registry::apply_payload(
            &mut registry.lock(),
            &payload("idle"),
            std::time::SystemTime::now(),
        );
        kaya_core::agents::state_registry::reconcile_observed_instance(
            &registry,
            "pane-1",
            "kimi-code",
            Some("42:1700000000"),
        );
        let observations =
            std::sync::Arc::new(parking_lot::Mutex::new(std::collections::HashMap::from([
                (
                    "pane-1".into(),
                    super::ObservationIdentity {
                        captured_at: None,
                        frame_fingerprint: None,
                        agent_id: Some("kimi-code".into()),
                        generation: Some("42:1700000000".into()),
                    },
                ),
            ])));
        let (sender, mut receiver) = tokio::sync::mpsc::channel(10);
        let sink = super::CoordinationStatusSink {
            journal_ready: Arc::new(tokio::sync::Notify::new()),
            inner: std::sync::Arc::new(kaya_core::agents::state_registry::RegistrySink::new(
                registry.clone(),
            )),
            sender,
            device_id: "device-a".into(),
            registry,
            observations,
            semantic_edges: Default::default(),
        };
        for kind in [
            "idle",
            "status_update",
            "busy",
            "status_update",
            "idle",
            "idle",
        ] {
            sink.emit(&payload(kind));
        }
        let mut progress = vec![];
        for _ in 0..6 {
            let (observation, semantic) = receiver.recv().await.unwrap();
            if semantic {
                progress.push(observation);
            }
        }
        assert_eq!(
            progress.len(),
            1,
            "seed idle, spinner/status frames and repeated idle do not trigger auto"
        );
        assert!(progress[0].source_event_id.starts_with("edge_"));
        assert_eq!(progress[0].instance.generation, "42:1700000000");
    }

    #[tokio::test]
    async fn coordination_sink_preserves_observation_frame_identity() {
        use kaya_core::pty::status_sink::AgentStatusSink as _;
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::apply_payload(
            &mut registry.lock(),
            &super::TuiInteractionPayload {
                kind: "busy",
                tab_id: "pane-1".into(),
                agent_id: "claude".into(),
                excerpt: "working".into(),
                options: vec![],
                status: None,
            },
            std::time::SystemTime::now(),
        );
        kaya_core::agents::state_registry::reconcile_observed_instance(
            &registry,
            "pane-1",
            "claude",
            Some("42:1700000000"),
        );
        let observations =
            std::sync::Arc::new(parking_lot::Mutex::new(std::collections::HashMap::from([
                (
                    "pane-1".to_string(),
                    super::ObservationIdentity {
                        captured_at: None,
                        frame_fingerprint: None,
                        agent_id: Some("claude".into()),
                        generation: Some("42:1700000000".into()),
                    },
                ),
            ])));
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let sink = super::CoordinationStatusSink {
            journal_ready: Arc::new(tokio::sync::Notify::new()),
            inner: std::sync::Arc::new(kaya_core::pty::status_sink::FanoutAgentStatusSink::new(
                vec![],
            )),
            sender,
            device_id: "device-a".into(),
            registry: registry.clone(),
            observations,
            semantic_edges: Default::default(),
        };
        sink.emit(&super::TuiInteractionPayload {
            kind: "idle",
            tab_id: "pane-1".into(),
            agent_id: "claude".into(),
            excerpt: "idle".into(),
            options: vec![],
            status: None,
        });
        let (observation, _) = receiver.recv().await.expect("observation");
        assert_eq!(observation.instance.device_id, "device-a");
        assert_eq!(observation.instance.pane_id, "pane-1");
        assert_eq!(observation.instance.agent_id, "claude");
        assert_eq!(observation.instance.generation, "42:1700000000");
        assert!(observation.source_event_id.starts_with("obs_"));
    }

    #[tokio::test]
    async fn coordination_sink_never_mixes_payload_agent_with_replacement_generation() {
        use kaya_core::pty::status_sink::AgentStatusSink as _;
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::apply_payload(
            &mut registry.lock(),
            &super::TuiInteractionPayload {
                kind: "busy",
                tab_id: "pane-1".into(),
                agent_id: "claude".into(),
                excerpt: "working".into(),
                options: vec![],
                status: None,
            },
            std::time::SystemTime::now(),
        );
        kaya_core::agents::state_registry::reconcile_observed_instance(
            &registry,
            "pane-1",
            "claude",
            Some("41:1699999999"),
        );
        let observations =
            std::sync::Arc::new(parking_lot::Mutex::new(std::collections::HashMap::from([
                (
                    "pane-1".to_string(),
                    super::ObservationIdentity {
                        captured_at: None,
                        frame_fingerprint: None,
                        agent_id: Some("kimi".into()),
                        generation: Some("42:1700000000".into()),
                    },
                ),
            ])));
        let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
        let sink = super::CoordinationStatusSink {
            journal_ready: Arc::new(tokio::sync::Notify::new()),
            inner: std::sync::Arc::new(kaya_core::pty::status_sink::FanoutAgentStatusSink::new(
                vec![],
            )),
            sender,
            device_id: "device-a".into(),
            registry,
            observations,
            semantic_edges: Default::default(),
        };
        for (kind, agent_id) in [("agent_exited", "claude"), ("resolved", "")] {
            sink.emit(&super::TuiInteractionPayload {
                kind,
                tab_id: "pane-1".into(),
                agent_id: agent_id.into(),
                excerpt: String::new(),
                options: vec![],
                status: None,
            });
            let (observation, _) = receiver.recv().await.expect("observation");
            assert_eq!(observation.instance.agent_id, "claude");
            assert_eq!(observation.instance.generation, "41:1699999999");
        }
    }
    #[tokio::test]
    async fn blocked_watcher_log_does_not_hold_observation_source() {
        use crate::agent_observation_commands::feed::{
            AgentObservationFeed, ObservationFeedValue, SampleOutcome,
        };
        let feed = Arc::new(AgentObservationFeed::new("test-epoch"));
        let update = feed.begin_source_update();
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::channel(1);
        let runner = tokio::spawn(super::finish_source_then_flush_logs(
            move || update.finish(vec![]),
            vec![()],
            move |_| {
                let sender = entered_tx.clone();
                async move {
                    sender.send(()).await.unwrap();
                    std::future::pending::<()>().await;
                }
            },
        ));
        entered_rx.recv().await.expect("log entered");
        assert_eq!(
            feed.sample_with(|| ObservationFeedValue {
                initialized: true,
                instances: vec![]
            }),
            SampleOutcome::Published
        );
        runner.abort();
        let _ = runner.await;
    }

    #[test]
    fn first_strong_watcher_sample_seeds_the_read_only_projection_without_legacy_events() {
        use kaya_core::agents::observation::screen::{
            InputState, ScreenActivity, ScreenObservation,
        };
        use kaya_core::agents::state_registry::{self, AgentRunState, ScreenObservationUpdate};

        let registry = state_registry::new_agent_state_registry();
        let mut observation = TabObservation::from_frame(
            "pane".into(),
            Some("codex".into()),
            kaya_core::pty::screen_frame::ScreenFrame::for_test("synthetic", 0),
            Some("42:100".into()),
            None,
        );
        let mut source = super::CapturedSafetyObservation {
            at: observation.frame.captured_at,
            fingerprint: "physical-frame".into(),
            ticket: Some(state_registry::begin_safety_observation_capture(
                &registry, "pane",
            )),
            writer_epoch: None,
            #[cfg(feature = "isolated-test")]
            negative_writer_epoch: None,
            #[cfg(feature = "isolated-test")]
            negative_process_before: None,
            #[cfg(feature = "isolated-test")]
            negative_process_after: None,
            foreground_start_verified: true,
            grid_alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            cwd_revision: 0,
            sampled_cwd: None,
            owner_id: None,
            fg_fd: None,
        };
        super::reconcile_coordination_observation(
            &registry,
            &observation,
            None,
            None,
            Some(&source),
            true,
        );
        assert!(state_registry::entry_snapshot(&registry, "pane").is_none());
        source.writer_epoch = Some("writer".into());
        source.foreground_start_verified = false;
        super::reconcile_coordination_observation(
            &registry,
            &observation,
            None,
            None,
            Some(&source),
            true,
        );
        assert!(state_registry::entry_snapshot(&registry, "pane").is_none());

        source.foreground_start_verified = true;
        observation.instance_generation = None;
        super::reconcile_coordination_observation(
            &registry,
            &observation,
            None,
            None,
            Some(&source),
            true,
        );
        assert!(state_registry::entry_snapshot(&registry, "pane").is_none());

        observation.instance_generation = Some("42:100".into());
        source.at += std::time::Duration::from_nanos(1);
        super::reconcile_coordination_observation(
            &registry,
            &observation,
            None,
            None,
            Some(&source),
            true,
        );
        assert!(state_registry::entry_snapshot(&registry, "pane").is_none());

        source.at = observation.frame.captured_at;
        super::reconcile_coordination_observation(
            &registry,
            &observation,
            None,
            None,
            Some(&source),
            true,
        );
        let screen = ScreenObservation {
            captured_at: observation.frame.captured_at,
            frame_fingerprint: observation.frame.frame_fingerprint.clone(),
            resize_generation: observation.resize_generation,
            activity: ScreenActivity::Unknown,
            input_state: InputState::Unknown,
        };
        state_registry::replace_screen_observations(
            &registry,
            std::collections::HashMap::from([(
                "pane".into(),
                ScreenObservationUpdate {
                    agent_id: "codex".into(),
                    instance_generation: Some("42:100".into()),
                    writer_epoch: Some("writer".into()),
                    observation: screen.clone(),
                },
            )]),
        );
        let entry = state_registry::entry_snapshot(&registry, "pane").expect("first strong sample");
        assert_eq!(entry.state, AgentRunState::Running);
        assert_eq!(
            entry.observed_instance_generation.as_deref(),
            Some("42:100")
        );
        assert_eq!(entry.screen_writer_epoch.as_deref(), Some("writer"));
        assert_eq!(entry.screen_observation, Some(screen));
        assert!(entry.runtime_idle_proof.is_none());
        assert!(entry.observation_captured_at.is_none());
    }

    #[test]
    fn vacant_first_capture_cannot_reconcile_over_newer_same_agent_entry() {
        use kaya_core::agents::state_registry::{self, AgentRunState};
        let registry = state_registry::new_agent_state_registry();
        let observation = TabObservation::from_frame(
            "pane".into(),
            Some("codex".into()),
            kaya_core::pty::screen_frame::ScreenFrame::for_test("synthetic", 0),
            Some("1:10".into()),
            None,
        );
        let source = super::CapturedSafetyObservation {
            at: observation.frame.captured_at,
            fingerprint: "physical-frame".into(),
            ticket: Some(state_registry::begin_safety_observation_capture(
                &registry, "pane",
            )),
            writer_epoch: Some("writer-a".into()),
            #[cfg(feature = "isolated-test")]
            negative_writer_epoch: None,
            #[cfg(feature = "isolated-test")]
            negative_process_before: None,
            #[cfg(feature = "isolated-test")]
            negative_process_after: None,
            foreground_start_verified: true,
            grid_alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            cwd_revision: 0,
            sampled_cwd: None,
            owner_id: None,
            fg_fd: None,
        };
        state_registry::seed(
            &registry,
            "pane",
            "codex",
            AgentRunState::Waiting,
            String::new(),
            vec![],
            None,
        );
        state_registry::reconcile_observed_instance(&registry, "pane", "codex", Some("2:20"));
        super::reconcile_coordination_observation(
            &registry,
            &observation,
            None,
            None,
            Some(&source),
            true,
        );
        let actual = state_registry::entry_snapshot(&registry, "pane").unwrap();
        assert_eq!(actual.state, AgentRunState::Waiting);
        assert_eq!(actual.observed_instance_generation.as_deref(), Some("2:20"));
    }

    #[test]
    fn stale_first_capture_does_not_seed_when_writer_or_grid_not_current() {
        use kaya_core::agents::state_registry;
        let registry = state_registry::new_agent_state_registry();
        let observation = TabObservation::from_frame(
            "pane".into(),
            Some("codex".into()),
            kaya_core::pty::screen_frame::ScreenFrame::for_test("synthetic", 0),
            Some("1:10".into()),
            None,
        );
        let source = super::CapturedSafetyObservation {
            at: observation.frame.captured_at,
            fingerprint: "physical-frame".into(),
            ticket: Some(state_registry::begin_safety_observation_capture(
                &registry, "pane",
            )),
            writer_epoch: Some("writer-a".into()),
            #[cfg(feature = "isolated-test")]
            negative_writer_epoch: None,
            #[cfg(feature = "isolated-test")]
            negative_process_before: None,
            #[cfg(feature = "isolated-test")]
            negative_process_after: None,
            foreground_start_verified: true,
            grid_alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            cwd_revision: 0,
            sampled_cwd: None,
            owner_id: None,
            fg_fd: None,
        };
        super::reconcile_coordination_observation(
            &registry,
            &observation,
            None,
            None,
            Some(&source),
            false,
        );
        assert!(state_registry::entry_snapshot(&registry, "pane").is_none());
    }

    #[test]
    fn coordination_missing_native_agent_breaks_history_before_async_observer() {
        use kaya_core::agents::state_registry::{
            entry_snapshot, new_agent_state_registry, reconcile_observed_instance, seed,
            AgentRunState,
        };
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane", "claude-code", Some("42:100"));
        let original = entry_snapshot(&registry, "pane")
            .unwrap()
            .cancellation_history;
        let mut observation = TabObservation::from_frame(
            "pane".into(),
            None,
            kaya_core::pty::screen_frame::ScreenFrame::for_test("", 0),
            None,
            None,
        );
        super::reconcile_coordination_observation(
            &registry,
            &observation,
            Some(std::time::Instant::now()),
            None,
            None,
            false,
        );
        let unknown = entry_snapshot(&registry, "pane").unwrap();
        assert!(unknown.observed_instance_generation.is_none());
        observation.agent_id = Some("claude-code".into());
        observation.instance_generation = Some("42:100".into());
        super::reconcile_coordination_observation(
            &registry,
            &observation,
            Some(std::time::Instant::now()),
            None,
            None,
            false,
        );
        let restored = entry_snapshot(&registry, "pane").unwrap();
        assert!(Arc::ptr_eq(&original, &restored.cancellation_history));
        // 生产reservation/cancel引用原Arc；未知轮次后不再允许证明continuous clean。
        assert!(restored.observation_captured_at.is_some());
    }

    #[test]
    fn peer_poll_ordering_updates_waiting_tickets_before_emit_and_projects_after_screen_sync() {
        // on_observations 会清理其他 pane 的全局票据，单独运行避免干扰并行测试。
        if crate::test_support::isolated_test(
            "interaction_watch_tauri::tests::peer_poll_ordering_updates_waiting_tickets_before_emit_and_projects_after_screen_sync",
        ) {
            return;
        }

        use kaya_core::agents::observation::screen::{
            PatternCategory, PatternHealthSnapshot, PatternHealthState, ScreenActivity,
            ScreenObservation,
        };
        use kaya_core::agents::state_projection::{
            ActivityProjection, AgentProjectionIdentity, AgentStateProjection,
            BackgroundProjection, ChannelHealth, EvidenceHealth, FieldFact, PendingProjection,
            PendingSlotProjection, ProjectedActivity, ProjectedTurn, RuntimeProjection,
        };
        use kaya_core::agents::state_registry::{
            entry_snapshot, new_agent_state_registry, reconcile_observed_instance,
            replace_pattern_health, replace_screen_observations, seed, AgentRunState,
            PatternHealthUpdate, RegistrySink, ScreenObservationUpdate,
        };
        use kaya_core::pty::status_sink::{AgentStatusSink, FanoutAgentStatusSink};
        use kaya_core::remote::peer_protocol::{PeerAgentEventKind, PeerFrameV2, PeerHelloV2};
        use kaya_core::remote::peer_registry::PeerRegistry;
        use kaya_core::remote::peer_sender::{PeerAgentSink, PeerSender};

        #[derive(Default)]
        struct RecordingPeerSender(parking_lot::Mutex<Vec<PeerFrameV2>>);
        impl PeerSender for RecordingPeerSender {
            fn send_to(&self, _target_device_id: &str, frame: PeerFrameV2) {
                self.0.lock().push(frame);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        kaya_core::remote::peer_access::save_peer_access(
            dir.path(),
            &kaya_core::remote::peer_access::PeerAccessConfig {
                version: kaya_core::remote::peer_access::PEER_ACCESS_SCHEMA_VERSION,
                enabled: true,
                devices: [(
                    peer_b.to_string(),
                    kaya_core::remote::peer_access::PeerDevicePolicy {
                        device_name: "B".into(),
                        mode: kaya_core::remote::peer_protocol::PeerAccessMode::Observe,
                        agents: vec![],
                    },
                )]
                .into_iter()
                .collect(),
            },
        )
        .unwrap();
        let tab = format!("watch-order-{}", uuid::Uuid::new_v4());
        let state_registry = new_agent_state_registry();
        seed(
            &state_registry,
            &tab,
            "kimi-code",
            AgentRunState::Busy,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&state_registry, &tab, "kimi-code", Some("77:1"));

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_b,
            &PeerHelloV2 {
                device_name: "B".into(),
                protocol_v: kaya_core::remote::peer_protocol::PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            1,
        );
        let peer_sender = Arc::new(RecordingPeerSender::default());
        let observer_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let obs_calls_ref = observer_calls.clone();
        let state_reg_ref = state_registry.clone();
        let tab_ref = tab.clone();
        let peer_sink = Arc::new(
            PeerAgentSink::new(
                peer_sender.clone(),
                peers,
                peer_a.into(),
                state_registry.clone(),
                dir.path().to_path_buf(),
            )
            .with_state_projection_observer(Arc::new(move || {
                assert!(
                    state_reg_ref.try_lock().is_some(),
                    "peer projection provider 必须在 registry 锁外调用"
                );
                obs_calls_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let snap = entry_snapshot(&state_reg_ref, &tab_ref).unwrap();
                let screen_act = snap
                    .screen_observation
                    .as_ref()
                    .map(|s| s.activity)
                    .unwrap_or(ScreenActivity::Unknown);
                let effective = match screen_act {
                    ScreenActivity::Waiting => ProjectedActivity::WaitingPermission,
                    ScreenActivity::IdleCandidate => ProjectedActivity::IdleCandidate,
                    ScreenActivity::Active => ProjectedActivity::Running,
                    ScreenActivity::Unknown => ProjectedActivity::Unknown,
                };
                vec![AgentStateProjection {
                    identity: AgentProjectionIdentity {
                        agent_id: "kimi-code".into(),
                        pane_id: tab_ref.clone(),
                        generation: Some("77:1".into()),
                        writer_epoch: None,
                    },
                    activity: ActivityProjection {
                        effective_value: effective,
                        native_activity: None,
                        screen_activity: screen_act,
                        source: Some(kaya_core::agents::state_projection::ProjectionSource::Screen),
                        confidence: None,
                        observed_at_ms: Some(1),
                        health: EvidenceHealth::Fresh,
                        conflict: false,
                    },
                    turn: ProjectedTurn::Unknown,
                    pending: PendingProjection {
                        permission: PendingSlotProjection {
                            count: 0,
                            state: kaya_core::agents::observation::PendingState::Unknown,
                            health: EvidenceHealth::Unknown,
                            observed_at_ms: None,
                        },
                        input: PendingSlotProjection {
                            count: 0,
                            state: kaya_core::agents::observation::PendingState::Unknown,
                            health: EvidenceHealth::Unknown,
                            observed_at_ms: None,
                        },
                        conflict: false,
                    },
                    background: BackgroundProjection {
                        known_count: 0,
                        completeness:
                            kaya_core::agents::observation::BackgroundCompleteness::Unknown,
                        health: EvidenceHealth::Unknown,
                        observed_at_ms: None,
                    },
                    runtime: RuntimeProjection {
                        model: FieldFact::unknown(),
                        thinking: FieldFact::unknown(),
                        permission: FieldFact::unknown(),
                        context: FieldFact::unknown(),
                    },
                    compatibility: None,
                    channel_health: ChannelHealth {
                        screen: EvidenceHealth::Fresh,
                        native_hook: EvidenceHealth::Unknown,
                    },
                    pattern_health: snap.pattern_health,
                }]
            })),
        );
        let sink_registry = Arc::new(super::AgentStatusSinkRegistry::new());
        sink_registry.register(
            "agent_state_registry",
            Arc::new(RegistrySink::new(state_registry.clone())),
        );
        sink_registry.register("peer_agent", peer_sink);
        let status_sink: Arc<dyn AgentStatusSink> =
            Arc::new(FanoutAgentStatusSink::new(vec![sink_registry]));

        let catalog = super::load_catalog();
        let (watcher, _) = InteractionWatcher::new(&catalog);
        let mut waiting_obs = obs(
            &tab,
            Some("kimi-code"),
            "  ▶ Run this command?\n   ▶ 1. Approve once\n     2. Reject",
        );
        waiting_obs.instance_generation = Some("77:1".into());
        let observations = vec![waiting_obs];

        // 1) 循环顶部: on_observations 在 emit 之前更新 waiting_tickets, 不触发全量投影刷新。
        status_sink.on_observations(&observations, &watcher);
        let ticket_token = kaya_core::remote::peer_agent_access::waiting_tickets()
            .lock()
            .unwrap()
            .projection(&tab, "kimi-code", "77:1")
            .unwrap()
            .token
            .clone();

        // 2) poll 事件扇出: emit("waiting") 立即命中第 1 步写入的新票。
        peer_sender.0.lock().clear();
        status_sink.emit(&super::TuiInteractionPayload {
            kind: "waiting",
            tab_id: tab.clone(),
            agent_id: "kimi-code".into(),
            excerpt: "Run this command?".into(),
            options: vec![],
            status: None,
        });
        assert!(peer_sender.0.lock().iter().any(|f| matches!(
            f,
            PeerFrameV2::AgentEvent(e)
                if e.event_kind == PeerAgentEventKind::Waiting
                    && e.waiting_token.as_deref() == Some(ticket_token.as_str())
        )));

        // 3) 入库本轮屏幕观察与 pattern health，再调 on_polled_observations。
        replace_screen_observations(
            &state_registry,
            [(
                tab.clone(),
                ScreenObservationUpdate {
                    agent_id: "kimi-code".into(),
                    instance_generation: Some("77:1".into()),
                    writer_epoch: None,
                    observation: ScreenObservation {
                        activity: ScreenActivity::Waiting,
                        input_state: kaya_core::agents::observation::screen::InputState::Unknown,
                        captured_at: std::time::Instant::now(),
                        frame_fingerprint: "fp-1".into(),
                        resize_generation: 0,
                    },
                },
            )]
            .into_iter()
            .collect(),
        );
        replace_pattern_health(
            &state_registry,
            [(
                tab.clone(),
                PatternHealthUpdate {
                    agent_id: "kimi-code".into(),
                    instance_generation: Some("77:1".into()),
                    entries: vec![PatternHealthSnapshot {
                        agent_id: "kimi-code".into(),
                        category: PatternCategory::Waiting,
                        state: PatternHealthState::Healthy,
                        last_match_ms: Some(1),
                        consecutive_misses: 0,
                        rows: 24,
                        cols: 80,
                        reason_code: None,
                    }],
                },
            )]
            .into_iter()
            .collect(),
        );
        peer_sender.0.lock().clear();
        let before_polled = observer_calls.load(std::sync::atomic::Ordering::SeqCst);
        status_sink.on_polled_observations(&observations, &watcher);
        assert_eq!(
            observer_calls.load(std::sync::atomic::Ordering::SeqCst),
            before_polled + 1
        );
        assert!(peer_sender.0.lock().iter().any(|f| matches!(
            f,
            PeerFrameV2::AgentEvent(e)
                if e.event_kind == PeerAgentEventKind::StatusUpdate
                    && e.state_projection.as_ref().is_some_and(|p| {
                        p.activity == ProjectedActivity::WaitingPermission
                    })
        )));

        // 同状态再次 on_polled_observations：去重语义保持不变。
        peer_sender.0.lock().clear();
        status_sink.on_polled_observations(&observations, &watcher);
        assert!(peer_sender.0.lock().is_empty());
    }

    #[test]
    fn old_agent_exit_does_not_wipe_replacement_generation_scrollback_baseline() {
        struct HomeResetGuard {
            prev_home: Option<String>,
            prev_up: Option<String>,
        }
        impl Drop for HomeResetGuard {
            fn drop(&mut self) {
                match &self.prev_home {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
                match &self.prev_up {
                    Some(v) => std::env::set_var("USERPROFILE", v),
                    None => std::env::remove_var("USERPROFILE"),
                }
            }
        }

        let _lock = crate::HOME_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let _guard = HomeResetGuard {
            prev_home: std::env::var("HOME").ok(),
            prev_up: std::env::var("USERPROFILE").ok(),
        };
        std::env::set_var("HOME", tmp.path());
        std::env::set_var("USERPROFILE", tmp.path());

        let tab_id = format!("tab-gen-race-{}", uuid::Uuid::new_v4().simple());
        let gen_1 = "100:1";
        let gen_2 = "200:2";

        // 1. gen-1 上线并写入各自滚动偏移基线，随后 gen-2 在同 tab 接替上线。
        crate::pty_tauri::append_scrollback_impl(&tab_id, b"gen1-line\n").unwrap();
        super::record_generation_scrollback_baseline(&tab_id, gen_1);
        let base_1 = super::generation_scrollback_baseline(&tab_id, gen_1).unwrap();
        assert!(base_1 > 0);

        crate::pty_tauri::append_scrollback_impl(&tab_id, b"gen2-line\n").unwrap();
        super::record_generation_scrollback_baseline(&tab_id, gen_2);
        let base_2 = super::generation_scrollback_baseline(&tab_id, gen_2).unwrap();
        assert!(base_2 > base_1);
        assert!(super::generation_scrollback_baseline(&tab_id, gen_1).is_none());

        // 2. gen-1 异步退出清理不得误删 gen-2 的基线。
        super::clear_generation_scrollback_baseline_if_generation(&tab_id, gen_1);
        assert_eq!(
            super::generation_scrollback_baseline(&tab_id, gen_2),
            Some(base_2),
            "旧实例 gen-1 退出清理不得清除新实例 gen-2 的 scrollback 基线"
        );

        // 3. watcher 延迟 AgentExited 清理（pending_exit 携带 gen-1）同样不得清除 gen-2。
        let mut tracker = super::ScrollbackGenerationTracker::default();
        let mut obs_gen1 = obs(&tab_id, Some("claude-code"), "running");
        obs_gen1.instance_generation = Some(gen_1.into());
        tracker.sync_observations(&[obs_gen1]);
        // 模拟中间经历一次无 agent 观察进入 pending_exit(gen-1)，随即 gen-2 已在外部记录新基线。
        tracker.sync_observations(&[obs(&tab_id, None, "$ ")]);
        super::record_generation_scrollback_baseline(&tab_id, gen_2);
        tracker.clear_exited_tabs([tab_id.as_str()]);
        assert_eq!(
            super::generation_scrollback_baseline(&tab_id, gen_2),
            Some(base_2),
            "滞后的 gen-1 AgentExited 清理不得擦除新实例 gen-2 基线"
        );

        // 4. gen-2 自身退出按代次清理可以移除。
        super::clear_generation_scrollback_baseline_if_generation(&tab_id, gen_2);
        assert!(super::generation_scrollback_baseline(&tab_id, gen_2).is_none());

        // 5. tab 关闭时的无条件清理仍可清除任意在位代次基线。
        super::record_generation_scrollback_baseline(&tab_id, gen_2);
        assert!(super::generation_scrollback_baseline(&tab_id, gen_2).is_some());
        super::clear_generation_scrollback_baseline(&tab_id);
        assert!(super::generation_scrollback_baseline(&tab_id, gen_2).is_none());

        crate::pty_tauri::delete_scrollback_impl(&tab_id).unwrap();
    }

    /// 回归锁（#17b）：联合真实 `InteractionWatcher::poll` 验证同 tab 上 Agent A -> B 切换与真实退出：
    /// (a) 同 tick 切换 `A(gen_1) -> B(gen_2)` 触发 `AgentExited(A)`：B 的基线必须完好；
    /// (b) 两 tick 切换 `A(gen_1) -> None(1 tick) -> B(gen_2)` 触发 `AgentExited(A)`：B 的基线必须完好；
    /// (c) 真实退出 `A(gen_1) -> None(2 ticks)` 触发 `AgentExited(A)`：A 的基线必须被清除。
    #[test]
    fn scrollback_generation_tracker_preserves_new_agent_baseline_on_switch_and_clears_genuine_exit(
    ) {
        use kaya_core::pty::interaction_watch::InteractionEvent;

        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let catalog = load_catalog();

        let run_tick = |watcher: &mut InteractionWatcher,
                        tracker: &mut super::ScrollbackGenerationTracker,
                        observations: &[TabObservation]|
         -> Vec<InteractionEvent> {
            tracker.sync_observations(observations);
            let events = watcher.poll(observations);
            let exited_tabs: std::collections::HashSet<&str> = events
                .iter()
                .filter_map(|e| match e {
                    InteractionEvent::AgentExited { tab_id, .. } => Some(tab_id.as_str()),
                    _ => None,
                })
                .collect();
            tracker.clear_exited_tabs(exited_tabs.iter().copied());
            events
        };

        // (a) 同 tick 切换：A (gen_1) -> B (gen_2)
        {
            let tab_id = format!("tab-switch-same-{}", uuid::Uuid::new_v4().simple());
            let (mut watcher, _) = InteractionWatcher::new(&catalog);
            let mut tracker = super::ScrollbackGenerationTracker::default();

            crate::pty_tauri::append_scrollback_impl(&tab_id, b"agent-a-output\n").unwrap();
            let mut obs_a = obs(&tab_id, Some("claude-code"), "running a");
            obs_a.instance_generation = Some("101:1".into());
            let _ = run_tick(&mut watcher, &mut tracker, &[obs_a]);
            assert!(super::generation_scrollback_baseline(&tab_id, "101:1").is_some());

            crate::pty_tauri::append_scrollback_impl(&tab_id, b"agent-b-start\n").unwrap();
            let mut obs_b = obs(&tab_id, Some("kimi-code"), "running b");
            obs_b.instance_generation = Some("202:2".into());
            let events = run_tick(&mut watcher, &mut tracker, &[obs_b]);
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    InteractionEvent::AgentExited { tab_id: t, agent_id }
                        if t == &tab_id && agent_id == "claude-code"
                )),
                "同 tick 切换应触发旧 Agent A 的 AgentExited 事件: {events:?}"
            );
            assert!(
                super::generation_scrollback_baseline(&tab_id, "101:1").is_none(),
                "旧 Agent A 基线应已清理"
            );
            assert!(
                super::generation_scrollback_baseline(&tab_id, "202:2").is_some(),
                "同 tick 切换到 Agent B 后，AgentExited(A) 绝不能清除 B 的基线"
            );
            crate::pty_tauri::delete_scrollback_impl(&tab_id).unwrap();
        }

        // (b) 两 tick 切换：A (gen_1) -> None (1 tick) -> B (gen_2)
        {
            let tab_id = format!("tab-switch-2tick-{}", uuid::Uuid::new_v4().simple());
            let (mut watcher, _) = InteractionWatcher::new(&catalog);
            let mut tracker = super::ScrollbackGenerationTracker::default();

            crate::pty_tauri::append_scrollback_impl(&tab_id, b"agent-a-output\n").unwrap();
            let mut obs_a = obs(&tab_id, Some("claude-code"), "running a");
            obs_a.instance_generation = Some("301:1".into());
            let _ = run_tick(&mut watcher, &mut tracker, &[obs_a]);
            assert!(super::generation_scrollback_baseline(&tab_id, "301:1").is_some());

            // Tick 2: 1 tick None（watcher 去抖暂不发 AgentExited，pending_exit 记录 301:1）
            let ev_none = run_tick(&mut watcher, &mut tracker, &[obs(&tab_id, None, "$ ")]);
            assert!(
                !ev_none
                    .iter()
                    .any(|e| matches!(e, InteractionEvent::AgentExited { .. })),
                "单 tick None 尚在去抖窗口，不应立刻发 AgentExited"
            );

            // Tick 3: 切到 B (gen_2)，watcher 立即发 AgentExited(A)
            crate::pty_tauri::append_scrollback_impl(&tab_id, b"agent-b-start\n").unwrap();
            let mut obs_b = obs(&tab_id, Some("kimi-code"), "running b");
            obs_b.instance_generation = Some("402:2".into());
            let ev_switch = run_tick(&mut watcher, &mut tracker, &[obs_b]);
            assert!(
                ev_switch.iter().any(|e| matches!(
                    e,
                    InteractionEvent::AgentExited { tab_id: t, agent_id }
                        if t == &tab_id && agent_id == "claude-code"
                )),
                "2-tick 切换应触发旧 Agent A 的 AgentExited 事件: {ev_switch:?}"
            );
            assert!(
                super::generation_scrollback_baseline(&tab_id, "301:1").is_none(),
                "旧 Agent A 基线应已清理"
            );
            assert!(
                super::generation_scrollback_baseline(&tab_id, "402:2").is_some(),
                "2-tick 切换到 Agent B 后，AgentExited(A) 绝不能清除 B 的基线"
            );
            crate::pty_tauri::delete_scrollback_impl(&tab_id).unwrap();
        }

        // (c) 真实退出：A (gen_1) -> None (2 ticks)
        {
            let tab_id = format!("tab-genuine-exit-{}", uuid::Uuid::new_v4().simple());
            let (mut watcher, _) = InteractionWatcher::new(&catalog);
            let mut tracker = super::ScrollbackGenerationTracker::default();

            crate::pty_tauri::append_scrollback_impl(&tab_id, b"agent-a-output\n").unwrap();
            let mut obs_a = obs(&tab_id, Some("claude-code"), "running a");
            obs_a.instance_generation = Some("501:1".into());
            let _ = run_tick(&mut watcher, &mut tracker, &[obs_a]);
            assert!(super::generation_scrollback_baseline(&tab_id, "501:1").is_some());

            let _ = run_tick(&mut watcher, &mut tracker, &[obs(&tab_id, None, "$ ")]);
            let ev_exit = run_tick(&mut watcher, &mut tracker, &[obs(&tab_id, None, "$ ")]);
            assert!(
                ev_exit.iter().any(|e| matches!(
                    e,
                    InteractionEvent::AgentExited { tab_id: t, agent_id }
                        if t == &tab_id && agent_id == "claude-code"
                )),
                "连续 2 tick None 应触发 AgentExited(A): {ev_exit:?}"
            );
            assert!(
                super::generation_scrollback_baseline(&tab_id, "501:1").is_none(),
                "真实退出后 A 的基线必须已清除"
            );
            crate::pty_tauri::delete_scrollback_impl(&tab_id).unwrap();
        }
    }

    /// 回归锁（P1-2）：真实采集路径中 `source.is_some()` 但 `owner_id.is_none()`
    /// （例如 `source.grid_alive == false` 或与当前 writer 失配）时，`sync_observations_with_capture`
    /// 必须 fail-closed 跳过记录，既不新建基线也不认领活跃 pipe 的 owner，亦不驱逐已有基线。
    #[test]
    fn scrollback_generation_tracker_skips_baseline_when_captured_source_lacks_owner_id() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();

        let tab_id = format!("tab-stale-capture-{}", uuid::Uuid::new_v4().simple());
        let owner_live = "owner-live-capture";
        let gen_stale = "701:1";
        let gen_live = "702:2";

        let pipe = Arc::new(crate::pty_tauri::ScrollbackSessionPipe::new(
            tab_id.clone(),
            owner_live.to_owned(),
        ));
        crate::pty_tauri::register_active_scrollback_pipe(pipe);

        let mut tracker = super::ScrollbackGenerationTracker::default();

        // 1. 真实采集路径下 source.owner_id = None -> 必须 fail-closed，不记录基线。
        let mut stale_obs = obs(&tab_id, Some("claude-code"), "running stale");
        stale_obs.instance_generation = Some(gen_stale.into());
        let mut stale_captured = std::collections::HashMap::new();
        stale_captured.insert(
            tab_id.clone(),
            super::CapturedSafetyObservation {
                at: std::time::Instant::now(),
                fingerprint: "fp-stale".into(),
                ticket: None,
                writer_epoch: None,
                #[cfg(feature = "isolated-test")]
                negative_writer_epoch: None,
                #[cfg(feature = "isolated-test")]
                negative_process_before: None,
                #[cfg(feature = "isolated-test")]
                negative_process_after: None,
                foreground_start_verified: false,
                grid_alive: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                cwd_revision: 0,
                sampled_cwd: None,
                owner_id: None,
                fg_fd: None,
            },
        );
        tracker.sync_observations_with_capture(std::slice::from_ref(&stale_obs), &stale_captured);
        tracker.sync_observations_with_capture(std::slice::from_ref(&stale_obs), &stale_captured);
        tracker.sync_observations_with_capture(std::slice::from_ref(&stale_obs), &stale_captured);
        assert!(
            super::generation_scrollback_baseline(&tab_id, gen_stale).is_none(),
            "captured source 缺少 owner_id 时绝不得建立基线或通配认领活跃 pipe"
        );
        assert_eq!(
            crate::pty_tauri::read_scrollback_for_generation(
                &tab_id,
                Some(owner_live),
                gen_stale,
                4096
            )
            .unwrap(),
            crate::pty_tauri::GenerationScrollbackRead::NoBaseline
        );

        // 2. 为有效 owner 采集。Unix 用真实空 PTY 核验基线，平台缺少排空证明时仍保留活体归属。
        #[cfg(unix)]
        let idle_pty = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        #[cfg(unix)]
        let fg_fd = Some(kaya_core::pty::dup_master_fd(idle_pty.master.as_ref()).unwrap());
        #[cfg(not(unix))]
        let fg_fd: Option<kaya_core::pty::FgDetectFd> = None;
        let expected_baseline = fg_fd.as_ref().map(|_| 0);
        let mut live_obs = obs(&tab_id, Some("claude-code"), "running live");
        live_obs.instance_generation = Some(gen_live.into());
        let mut live_captured = std::collections::HashMap::new();
        live_captured.insert(
            tab_id.clone(),
            super::CapturedSafetyObservation {
                at: std::time::Instant::now(),
                fingerprint: "fp-live".into(),
                ticket: None,
                writer_epoch: None,
                #[cfg(feature = "isolated-test")]
                negative_writer_epoch: None,
                #[cfg(feature = "isolated-test")]
                negative_process_before: None,
                #[cfg(feature = "isolated-test")]
                negative_process_after: None,
                foreground_start_verified: true,
                grid_alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                cwd_revision: 0,
                sampled_cwd: None,
                owner_id: Some(owner_live.to_owned()),
                fg_fd,
            },
        );
        tracker.sync_observations_with_capture(std::slice::from_ref(&live_obs), &live_captured);
        assert_eq!(
            super::generation_scrollback_baseline(&tab_id, gen_live),
            expected_baseline
        );

        tracker.sync_observations_with_capture(std::slice::from_ref(&stale_obs), &stale_captured);
        assert_eq!(
            super::generation_scrollback_baseline(&tab_id, gen_live),
            expected_baseline,
            "缺少 owner_id 的过期采集绝不得覆盖或清理已有 live 基线"
        );
        assert_eq!(
            tracker.active.get(&tab_id),
            Some(&(Some(owner_live.to_owned()), gen_live.to_owned()))
        );

        crate::pty_tauri::delete_scrollback_impl(&tab_id).unwrap();
    }
}

#[cfg(test)]
#[path = "interaction_watch_agy_test.rs"]
mod agy_status_tests;
