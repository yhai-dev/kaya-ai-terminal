//! 本机用户的感知安装与续接暂停入口；不暴露给 LLM / IM / peer。
use crate::agent_observation_tauri::{
    ObservationCollector, ObservationInstanceSnapshot, StateProjectionInstanceSnapshot,
};
use kaya_core::agents::{
    config::agent_home,
    observation::{
        identity::ExactVersionInvocation, AutomaticContinuationFence, BindingCompatibility,
        CapabilityEvidenceWire, NativeObservation, ObservationCapability,
    },
    observation_install::{
        compatibility_for, requires_official_validator, ConfigValidator, HelperArtifact,
        ObservationCompatibility, ObservationInstallState, ObservationInstallStatus,
        ObservationInstaller, ObservationTarget, OfficialConfigValidator, VALIDATOR_UNAVAILABLE,
    },
    state_projection::{
        project_instance, AgentStateProjection, CompatibilityInput, FieldFact, ProjectionInput,
    },
    state_registry::{self, AgentInstanceState, AgentRunState, AgentStateRegistry},
};
use kaya_core::llm::scrub::{scrub_text, ScrubLevel};
use kaya_core::pty::TerminalWriterStore;
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tauri::{Emitter, Manager};
#[path = "agent_observation_feed.rs"]
pub(crate) mod feed;
#[path = "agent_observation_commands/post_install.rs"]
mod post_install;
use post_install::{CapturedInstallIntent, PostInstallResult, PostInstallTracker};

struct PaneIdentitySample {
    pty: crate::pty_tauri::PtyObservationIdentity,
    generation: String,
    cli_process: feed::CliProcessEvidence,
}

pub(crate) struct AgentObservationState {
    pub root: PathBuf,
    pub epoch: String,
    pub fence: Arc<AutomaticContinuationFence>,
    collector: parking_lot::RwLock<Option<Arc<ObservationCollector>>>,
    install_results: parking_lot::RwLock<PostInstallTracker>,
    detections: parking_lot::RwLock<HashMap<String, Detection>>,
    detection_serial: parking_lot::Mutex<()>,
    /// 与 watcher / PTY 共享的同一句柄；Collector 不可用时仍用于屏幕投影。
    writers: parking_lot::RwLock<Option<TerminalWriterStore>>,
    watcher: parking_lot::RwLock<Option<AgentStateRegistry>>,
    device_id: parking_lot::RwLock<Option<String>>,
    feed: Arc<feed::AgentObservationFeed>,
}
impl AgentObservationState {
    #[cfg(all(target_os = "macos", feature = "isolated-test"))]
    pub(crate) fn isolated_socket(&self, run_root: &std::path::Path) -> Option<(PathBuf, String)> {
        self.collector.read().as_ref()?.isolated_socket(run_root)
    }
    /// 在开放任何桌面自动写入口前恢复；无数据根也保留 unavailable 的否决。
    pub fn new(writers: &kaya_core::pty::TerminalWriterStore) -> Self {
        Self::with_root(
            kaya_core::data_root::kaya_root().unwrap_or_default(),
            writers,
        )
    }

    /// 显式数据根构造：生产经 `new()` 取 `~/.kaya`；测试夹具注入 tempdir，
    /// 绝不读真实用户数据根，也不依赖进程全局 HOME。
    pub(crate) fn with_root(root: PathBuf, writers: &kaya_core::pty::TerminalWriterStore) -> Self {
        let epoch = uuid::Uuid::new_v4().to_string();
        let boot = kaya_core::agents::observation::transport::native::boot_identity();
        let path = (!root.as_os_str().is_empty())
            .then(|| root.join("agent-observation/automation-scopes.json"));
        let fence = Arc::new(AutomaticContinuationFence::load_for_bootstrap(
            path.as_deref(),
            &epoch,
            boot.as_deref(),
        ));
        writers.set_automatic_continuation_fence(fence.clone());
        writers.refresh_observation_required_agents(|| {
            if root.as_os_str().is_empty() {
                Err(())
            } else {
                kaya_core::agents::observation_install::load_enabled_consent(&root)
                    .map(|items| items.into_iter().map(|item| item.agent_id).collect())
                    .map_err(|_| ())
            }
        });
        let feed = Arc::new(feed::AgentObservationFeed::new(epoch.clone()));
        Self {
            root,
            epoch,
            feed,
            fence,
            collector: Default::default(),
            install_results: Default::default(),
            detections: Default::default(),
            detection_serial: Default::default(),
            // 同一写 store 的只读句柄：writer epoch 只从当前写域读取。
            writers: parking_lot::RwLock::new(Some(writers.clone())),
            watcher: Default::default(),
            device_id: Default::default(),
        }
    }
    pub fn start(
        &self,
        device_id: String,
        writers: kaya_core::pty::TerminalWriterStore,
        registry: AgentStateRegistry,
    ) {
        // 先保留同一个 registry / writer store：Collector 绑定失败或本机未启用
        // Hook 时，屏幕实例仍由这两份句柄投影，绝不因 Collector 缺席而消失。
        let source_update = self.feed.begin_source_update();
        *self.writers.write() = Some(writers.clone());
        *self.watcher.write() = Some(registry.clone());
        *self.device_id.write() = Some(device_id.clone());
        source_update.finish(vec![]);
        if self.root.as_os_str().is_empty() {
            return;
        }
        let installer = ObservationInstaller::new(&self.root, None);
        if let Ok(targets) = installer.installed_targets() {
            for target in targets {
                let _ = installer.recover(&target);
            }
        }
        // 恢复可能撤销 pending 安装；即便 Collector 无法启动，也要发布当前限制。
        writers.refresh_observation_required_agents(|| {
            kaya_core::agents::observation_install::load_enabled_consent(&self.root)
                .map(|items| items.into_iter().map(|item| item.agent_id).collect())
                .map_err(|_| ())
        });
        if let Ok(collector) = ObservationCollector::start(
            self.root.clone(),
            device_id,
            self.epoch.clone(),
            writers,
            registry,
            self.fence.clone(),
        ) {
            collector.attach_observation_feed(self.observation_feed());
            let source_update = self.feed.begin_source_update();
            *self.collector.write() = Some(collector);
            source_update.finish(vec![]);
        }
    }
    pub fn shutdown(&self) {
        self.feed.shutdown();
        if let Some(collector) = self.collector.read().as_ref() {
            collector.shutdown();
        }
    }
    pub fn native(
        &self,
        instance: &kaya_core::coordination::model::AgentInstanceKey,
    ) -> Option<NativeObservation> {
        self.collector
            .read()
            .as_ref()?
            .snapshot(&instance.agent_id)
            .into_iter()
            .find(|entry| {
                entry.consent_current
                    && entry.tab_id == instance.pane_id
                    && entry.generation == instance.generation
            })
            .map(|entry| entry.native_observation)
    }
    /// 统一只读投影：engine / IPC 共用的唯一装配入口。
    ///
    /// 只返回与 `pane + agent + generation` 逐字同身份的投影；未完成身份对账、
    /// 代号缺失 / 不同或实例已退出都返回 `None`（不做晚绑定）。
    pub fn projection(
        &self,
        instance: &kaya_core::coordination::model::AgentInstanceKey,
    ) -> Option<AgentStateProjection> {
        self.state_projection_snapshots(Some(&instance.agent_id))
            .into_iter()
            .find(|entry| {
                entry.tab_id == instance.pane_id
                    && entry.state_projection.identity.generation.as_deref()
                        == Some(instance.generation.as_str())
            })
            .map(|entry| entry.state_projection)
    }
    pub(crate) fn observation_feed(&self) -> Arc<feed::AgentObservationFeed> {
        self.feed.clone()
    }

    /// 候选屏幕必须有源捕获的 writer 锚，并在融合前后证实 PTY 与 CLI 未换代。
    pub(crate) fn sample_for_feed(
        &self,
        pty: &crate::pty_tauri::PtyState,
        catalog: &kaya_core::agents::catalog::Catalog,
    ) -> feed::ObservationFeedValue {
        self.sample_observations(pty, catalog, None, &HashSet::new())
    }

    pub(crate) fn sample_current_instance(
        &self,
        pty: &crate::pty_tauri::PtyState,
        catalog: &kaya_core::agents::catalog::Catalog,
        pane_id: &str,
    ) -> Option<feed::FeedInstance> {
        self.with_current_instance(pty, catalog, pane_id, false, |row, _| row)
    }

    pub(crate) fn with_current_instance<R>(
        &self,
        pty: &crate::pty_tauri::PtyState,
        catalog: &kaya_core::agents::catalog::Catalog,
        pane_id: &str,
        require_consumed_edges: bool,
        commit: impl FnOnce(
            feed::FeedInstance,
            &kaya_core::agents::observation::feed::ObservationFrame<
                feed::ObservationFeedValue,
                feed::ObservationEdge,
            >,
        ) -> R,
    ) -> Option<R> {
        self.feed
            .with_current_source(
                || {
                    self.sample_observations(pty, catalog, Some(pane_id), &HashSet::new())
                        .instances
                        .pop()
                },
                |row, source| {
                    if require_consumed_edges
                        && (source.gap_pending
                            || source
                                .pending_edges
                                .iter()
                                .any(|edge| edge.pane_id == pane_id))
                    {
                        return None;
                    }
                    row.map(|row| commit(row, source.frame))
                },
            )
            .flatten()
    }

    fn sample_observations(
        &self,
        pty: &crate::pty_tauri::PtyState,
        catalog: &kaya_core::agents::catalog::Catalog,
        only_pane: Option<&str>,
        supervised_panes: &HashSet<String>,
    ) -> feed::ObservationFeedValue {
        use feed::CliProcessEvidence;
        use kaya_core::agents::{instance, running};

        let collector = self.collector.read().clone();
        self.sample_observation_rows(
            only_pane,
            |pane, expected_agent| {
                let pty_id = pty.observation_identity(pane)?;
                let generation =
                    instance::foreground_instance(&pty.terminal_writers, pane, catalog)
                        .filter(|identity| identity.started_at != 0)?;
                // 受监督 pane 和单实例末检实采 CLI，以识别屏幕不变时的进程换代。
                let cli_process = if only_pane.is_some() || supervised_panes.contains(pane) {
                    let read_cli = || {
                        let (domain, _, _, fd) = pty.terminal_writers.write_domain(pane)?;
                        if domain.registration_id() != pty_id.writer_registration {
                            return None;
                        }
                        let running::DetectOutcome::Agent(agent) =
                            running::foreground_agent_outcome(&fd, catalog)
                        else {
                            return None;
                        };
                        if agent.agent_id != expected_agent {
                            return None;
                        }
                        let started_at = instance::process_started_at(agent.pid);
                        (started_at != 0).then_some(instance::InstanceIdentity {
                            pid: agent.pid,
                            started_at,
                        })
                    };
                    read_cli().map_or(CliProcessEvidence::Unproven, CliProcessEvidence::Verified)
                } else {
                    CliProcessEvidence::NotRequested
                };
                (pty.observation_identity(pane).as_ref() == Some(&pty_id)).then(|| {
                    PaneIdentitySample {
                        pty: pty_id,
                        generation: generation.generation(),
                        cli_process,
                    }
                })
            },
            |screens| {
                let Some(collector) = &collector else {
                    return Vec::new();
                };
                let mut agents: Vec<_> = screens
                    .iter()
                    .map(|(_, instance)| instance.agent_id.as_str())
                    .collect();
                agents.sort_unstable();
                agents.dedup();
                agents
                    .into_iter()
                    .flat_map(|agent| collector.snapshot(agent))
                    .collect()
            },
        )
    }

    fn sample_observation_rows(
        &self,
        only_pane: Option<&str>,
        sample_identity: impl Fn(&str, &str) -> Option<PaneIdentitySample>,
        native_snapshots: impl FnOnce(
            &[(String, AgentInstanceState)],
        ) -> Vec<ObservationInstanceSnapshot>,
    ) -> feed::ObservationFeedValue {
        let Some(watcher) = self.watcher.read().clone() else {
            return feed::ObservationFeedValue {
                initialized: false,
                instances: Vec::new(),
            };
        };
        let screens = if let Some(pane) = only_pane {
            state_registry::entry_snapshot(&watcher, pane)
                .map(|entry| vec![(pane.to_owned(), entry)])
                .unwrap_or_default()
        } else {
            state_registry::snapshot(&watcher)
        };
        let first: HashMap<_, _> = screens
            .iter()
            .filter_map(|(pane, screen)| {
                Some((pane.clone(), sample_identity(pane, &screen.agent_id)?))
            })
            .collect();
        let mut source: HashMap<_, _> = screens
            .iter()
            .map(|(pane, instance)| (pane.clone(), instance.clone()))
            .collect();
        let native = native_snapshots(&screens)
            .into_iter()
            .filter(|entry| {
                first.get(&entry.tab_id).is_some_and(|sample| {
                    sample.generation == entry.generation
                        && sample.pty.writer_registration == entry.writer_registration
                })
            })
            .collect();
        let device_id = self.device_id.read().clone();
        let writers = self.writers.read().clone();
        let projections = fuse_state_projection_snapshots(
            screens,
            native,
            writers.as_ref(),
            observation_now_ms(),
        );
        let instances = projections
            .into_iter()
            .map(|entry| {
                let original = source.remove(&entry.tab_id);
                let before = first.get(&entry.tab_id);
                let after = sample_identity(&entry.tab_id, &entry.agent_id);
                let generation = (!entry.generation.is_empty()).then_some(entry.generation.clone());
                let anchor = (|| {
                    let original = original.as_ref()?;
                    let before = before?;
                    let after = after?;
                    if original.screen_observation.is_none()
                        || before.generation != after.generation
                        || entry.state_projection.identity.writer_epoch.as_deref()
                            != Some(after.pty.writer_registration.as_str())
                        || !feed::screen_anchor_matches(
                            original.screen_writer_epoch.as_deref(),
                            generation.as_deref(),
                            Some(after.generation.as_str()),
                            Some(&before.pty),
                            Some(&after.pty),
                        )
                    {
                        return None;
                    }
                    // CLI 双采结果只约束监督许可。PTY 和原生绑定仍各自核验。
                    let cli_process = if before.cli_process == after.cli_process {
                        after.cli_process
                    } else {
                        feed::CliProcessEvidence::Unproven
                    };
                    Some(feed::StrongObservationAnchor {
                        device_id: device_id.clone(),
                        pane_id: entry.tab_id.clone(),
                        agent_id: entry.agent_id.clone(),
                        generation: generation.clone()?,
                        cli_process,
                        pty: after.pty,
                        native: entry.native_anchor.clone(),
                    })
                })();
                let valid = anchor.is_some();
                let session_id = anchor.as_ref().map(|anchor| anchor.pty.session_id.clone());
                let automation_scope = if valid {
                    entry.automation_scope.map(Into::into)
                } else {
                    None
                };
                feed::FeedInstance {
                    #[cfg(feature = "isolated-test")]
                    screen_captured_at: if valid {
                        original
                            .as_ref()
                            .and_then(|instance| instance.screen_observation.as_ref())
                            .map(|screen| screen.captured_at)
                    } else {
                        None
                    },
                    #[cfg(feature = "isolated-test")]
                    screen_input_state: if valid {
                        original
                            .as_ref()
                            .and_then(|instance| instance.screen_observation.as_ref())
                            .map(|screen| screen.input_state)
                    } else {
                        None
                    },
                    #[cfg(feature = "isolated-test")]
                    screen_capture_stamp: anchor.as_ref().and_then(|anchor| {
                        let screen = original.as_ref()?.screen_observation.as_ref()?;
                        self.feed.screen_capture_stamp(anchor, screen)
                    }),
                    pane_id: entry.tab_id,
                    agent_id: entry.agent_id,
                    generation,
                    session_id,
                    automation_scope,
                    projection: valid.then(|| scrub_state_projection(entry.state_projection)),
                    anchor,
                }
            })
            .collect();
        feed::ObservationFeedValue {
            initialized: true,
            instances,
        }
    }

    /// watcher 全量屏幕实例左连接原生绑定；锁外融合，不建立第三套写权威。
    pub(crate) fn state_projection_snapshots(
        &self,
        agent_filter: Option<&str>,
    ) -> Vec<StateProjectionInstanceSnapshot> {
        let Some(watcher) = self.watcher.read().clone() else {
            return Vec::new();
        };
        // 先在 registry 锁内克隆并释放，再取 collector / writer 快照并做纯融合。
        let screens = state_registry::snapshot(&watcher)
            .into_iter()
            .filter(|(_, instance)| agent_filter.is_none_or(|agent| instance.agent_id == agent))
            .collect::<Vec<_>>();
        // 显式先 clone 再匹配，读锁不跨 collector.snapshot 持有。
        let collector = self.collector.read().clone();
        let native = match collector {
            Some(collector) => {
                let mut agents = screens
                    .iter()
                    .map(|(_, instance)| instance.agent_id.clone())
                    .collect::<Vec<_>>();
                agents.sort();
                agents.dedup();
                agents
                    .into_iter()
                    .flat_map(|agent| collector.snapshot(&agent))
                    .collect()
            }
            // Collector 不可用 = 没有原生证据，屏幕投影照常。
            None => Vec::new(),
        };
        let writers = self.writers.read().clone();
        fuse_state_projection_snapshots(screens, native, writers.as_ref(), observation_now_ms())
    }
}

fn observation_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// 纯融合：屏幕快照（已克隆）+ 原生绑定快照 + 当前写 store。
///
/// 只有 `pane + agent + generation` 三者逐字相同才允许融合原生事实与兼容性；
/// 未完成身份对账 / 代号缺失 / 不同一律保持 screen-only 投影。writer epoch 是
/// 当前写域的不透明注册身份，逐字透传，绝不解析成数字。函数内不取 registry
/// 锁、不做 IO，也不回写任何权威。
fn fuse_state_projection_snapshots(
    screens: Vec<(String, AgentInstanceState)>,
    native: Vec<ObservationInstanceSnapshot>,
    writers: Option<&TerminalWriterStore>,
    now_ms: u64,
) -> Vec<StateProjectionInstanceSnapshot> {
    let mut native_by_identity: HashMap<(String, String, String), ObservationInstanceSnapshot> =
        HashMap::new();
    for entry in native {
        let key = (
            entry.tab_id.clone(),
            entry.agent_id.clone(),
            entry.generation.clone(),
        );
        native_by_identity.entry(key).or_insert(entry);
    }
    let mut snapshots = Vec::with_capacity(screens.len());
    for (pane_id, instance) in screens {
        // 已退出实例没有「当前」事实，不作为统一投影条目。
        if instance.state == AgentRunState::Exited {
            continue;
        }
        let generation = instance
            .observed_instance_checked
            .then(|| instance.observed_instance_generation.clone())
            .flatten()
            .filter(|generation| !generation.is_empty());
        let key = generation.as_ref().map(|generation| {
            (
                pane_id.clone(),
                instance.agent_id.clone(),
                generation.clone(),
            )
        });
        let matched = key.and_then(|key| native_by_identity.remove(&key));
        let writer_epoch = writers
            .and_then(|store| store.write_domain(&pane_id))
            .map(|(domain, ..)| domain.registration_id().to_owned());
        let automation_scope = matched.as_ref().and_then(|entry| {
            entry
                .automation_scope
                .as_ref()
                .filter(|scope| {
                    entry.consent_current
                        || (scope.state
                            != kaya_core::agents::observation::AutomationScopeState::Open
                            && writer_epoch.as_deref() == Some(entry.writer_registration.as_str()))
                })
                .cloned()
        });
        let fused = matched.filter(|entry| entry.consent_current);
        let projection = project_instance(ProjectionInput {
            pane_id: pane_id.clone(),
            instance,
            native: fused.as_ref().map(|entry| entry.native_observation.clone()),
            writer_epoch,
            now_ms,
            compatibility: fused.as_ref().map(|entry| CompatibilityInput {
                state: entry.compatibility,
                compatibility_epoch: entry.compatibility_epoch,
                capabilities: entry.native_observation.capability_evidence.clone(),
            }),
        });
        snapshots.push(StateProjectionInstanceSnapshot {
            tab_id: pane_id,
            agent_id: projection.identity.agent_id.clone(),
            generation: projection.identity.generation.clone().unwrap_or_default(),
            native_observation: fused.as_ref().map(|entry| entry.native_observation.clone()),
            automation_scope,
            compatibility: fused.as_ref().map(|entry| entry.compatibility),
            compatibility_epoch: fused.as_ref().map(|entry| entry.compatibility_epoch),
            compatibility_reason: fused.as_ref().and_then(|entry| entry.compatibility_reason),
            installed_version: fused
                .as_ref()
                .map(|entry| entry.installed_version.clone())
                .filter(|version| !version.is_empty()),
            state_projection: projection,
            native_anchor: fused.as_ref().and_then(|entry| entry.native_anchor.clone()),
        });
    }
    snapshots
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct AutomationScopeDto {
    scope_id: String,
    revision: String,
    state: kaya_core::agents::observation::AutomationScopeState,
    reason: kaya_core::agents::observation::FenceReason,
}
impl From<kaya_core::agents::observation::ScopeSnapshot> for AutomationScopeDto {
    fn from(scope: kaya_core::agents::observation::ScopeSnapshot) -> Self {
        Self {
            scope_id: scope.scope_id,
            revision: scope.revision.to_string(),
            state: scope.state,
            reason: scope.reason,
        }
    }
}
#[derive(Serialize)]
pub(crate) struct ObservationInstanceDto {
    tab_id: String,
    agent_id: String,
    generation: String,
    /// 旧 native wire：只有存在真实 Hook 绑定时才出现，schema=1 形状不变。
    #[serde(skip_serializing_if = "Option::is_none")]
    native_observation: Option<NativeObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    automation_scope: Option<AutomationScopeDto>,
    /// 内存兼容性；screen-only 实例缺省（不猜 stable）。
    #[serde(skip_serializing_if = "Option::is_none")]
    compatibility: Option<BindingCompatibility>,
    /// 固定闭集原因；仅人工 repair 诊断，不含安装 ID。
    #[serde(skip_serializing_if = "Option::is_none")]
    compatibility_reason: Option<&'static str>,
    /// 十进制字符串：epoch 可超过 JS Number 安全整数；screen-only 缺省。
    #[serde(skip_serializing_if = "Option::is_none")]
    compatibility_epoch: Option<String>,
    /// 绑定时 consent 记录的安装版本；没有同意证据时缺省。
    #[serde(skip_serializing_if = "Option::is_none")]
    installed_version: Option<String>,
    /// 本次 / 最近一次探测到的当前版本；未知为 null，绝不用安装版本冒充。
    current_version: Option<String>,
    /// 每能力独立证据；与 `native_observation.capability_evidence` 同源。
    capability_evidence: BTreeMap<ObservationCapability, CapabilityEvidenceWire>,
    /// 统一投影 schema；当前固定 1。旧消费者忽略新增可选字段。
    #[serde(skip_serializing_if = "Option::is_none")]
    state_projection_schema: Option<u32>,
    /// 统一只读投影（Strict scrub 后的出口）；不是执行许可。
    #[serde(skip_serializing_if = "Option::is_none")]
    state_projection: Option<AgentStateProjection>,
}
/// 当前版本只作诊断：来自探测缓存，缺失保持 unknown；安装版本来自每绑定 consent。
#[derive(Clone, Default)]
struct InstanceVersions {
    current_version: Option<String>,
}
fn instance_dto(
    entry: StateProjectionInstanceSnapshot,
    versions: InstanceVersions,
) -> ObservationInstanceDto {
    let capability_evidence = entry
        .native_observation
        .as_ref()
        .map(|native| native.capability_evidence.clone())
        .unwrap_or_default();
    ObservationInstanceDto {
        tab_id: entry.tab_id,
        agent_id: entry.agent_id,
        generation: entry.generation,
        native_observation: entry.native_observation,
        automation_scope: entry.automation_scope.map(Into::into),
        compatibility: entry.compatibility,
        compatibility_reason: entry.compatibility_reason,
        compatibility_epoch: entry.compatibility_epoch.map(|epoch| epoch.to_string()),
        installed_version: entry.installed_version,
        current_version: versions.current_version,
        capability_evidence,
        state_projection_schema: Some(1),
        state_projection: Some(scrub_state_projection(entry.state_projection)),
    }
}

/// IPC 出口的二次 Strict scrub。
///
/// registry / watcher 内的屏幕解析值已按原路径 scrub 过一次，但统一投影是新的
/// 出口，必须在序列化前再执行一次（模型 / 思考 / Permission / context 明细）。
/// 身份、枚举、计数与健康状态不含正文，原样保留；writer 注册身份是逐字比较
/// 的不透明串，绝不 scrub / 解析。
fn scrub_state_projection(mut projection: AgentStateProjection) -> AgentStateProjection {
    let scrub = |value: String| scrub_text(&value, ScrubLevel::Strict).text;
    for fact in [
        &mut projection.runtime.model,
        &mut projection.runtime.thinking,
        &mut projection.runtime.permission,
    ] {
        scrub_fact(fact, &scrub);
    }
    if let Some(context) = projection.runtime.context.value.as_mut() {
        if let Some(detail) = context.detail.take() {
            context.detail = Some(scrub(detail));
        }
    }
    projection
}

fn scrub_fact(fact: &mut FieldFact<String>, scrub: &impl Fn(String) -> String) {
    if let Some(value) = fact.value.take() {
        fact.value = Some(scrub(value));
    }
}
#[derive(Serialize)]
struct ObservationTargetDto {
    target_id: String,
    config_location: String,
}
pub(crate) fn begin_install_operation(app: &tauri::AppHandle, agent_id: &str, operation_id: &str) {
    app.state::<Arc<AgentObservationState>>()
        .install_results
        .write()
        .begin(agent_id, operation_id);
}

/// prepare 后、启动安装进程前捕获；未安装的 CLI 无需先猜版本。
/// 失败仅阻止感知接入，不阻止用户要求的 Agent 安装。
pub(crate) fn capture_install_intent(
    app: &tauri::AppHandle,
    agent_id: &str,
    operation_id: &str,
) -> Result<CapturedInstallIntent, String> {
    let state = app.state::<Arc<AgentObservationState>>();
    let config = agent_home(agent_id).map_err(|_| "observation_target_unavailable")?;
    let target = ObservationTarget::resolve(agent_id, "", &config, &state.root)?;
    let status = ObservationInstaller::new(&state.root, None).inspect(&target)?;
    Ok(CapturedInstallIntent {
        operation_id: operation_id.into(),
        agent_id: agent_id.into(),
        target_id: status.target_id,
        expected_revision: status.revision,
    })
}
pub(crate) fn record_install_outcome(
    app: &tauri::AppHandle,
    agent_id: &str,
    operation_id: String,
    target_id: Option<String>,
    result: Result<(), String>,
) {
    let state = app.state::<Arc<AgentObservationState>>();
    state.install_results.write().record(
        agent_id,
        PostInstallResult {
            operation_id,
            target_id,
            success: result.is_ok(),
            reason_code: result
                .err()
                .map(|_| "observation_install_failed".to_owned()),
        },
    );
}

#[derive(Serialize)]
pub(crate) struct ObservationInstallStatusDto {
    #[serde(flatten)]
    status: ObservationInstallStatus,
    unsupported_capabilities: Vec<ObservationCapability>,
}

impl std::ops::Deref for ObservationInstallStatusDto {
    type Target = ObservationInstallStatus;

    fn deref(&self) -> &Self::Target {
        &self.status
    }
}

impl From<ObservationInstallStatus> for ObservationInstallStatusDto {
    fn from(status: ObservationInstallStatus) -> Self {
        let unsupported_capabilities = descriptor_unsupported_capabilities(&status);
        Self {
            status,
            unsupported_capabilities,
        }
    }
}

/// 安装层能力矩阵中由 adapter descriptor 明确标记不支持的项；
/// 与 `registry::initial_capability_evidence` 同源。冷缓存 `version_unknown`、
/// 平台不支持、未检测到或历史目标一律留空（前端保持 `unknown`）。
fn descriptor_unsupported_capabilities(
    installation: &ObservationInstallStatus,
) -> Vec<ObservationCapability> {
    if installation.historical_target
        || installation.compatibility != ObservationCompatibility::Experimental
    {
        return Vec::new();
    }
    let Some(agent) = kaya_core::agents::observation::AgentId::parse(&installation.agent_id) else {
        return Vec::new();
    };
    ObservationCapability::ALL
        .into_iter()
        .filter(|capability| {
            !kaya_core::agents::observation::adapters::capability_supported(agent, *capability)
        })
        .collect()
}

#[derive(Serialize)]
#[allow(dead_code)]
pub(crate) struct ObservationStatus {
    targets: Vec<ObservationTargetDto>,
    installation: ObservationInstallStatusDto,
    instances: Vec<ObservationInstanceDto>,
    /// 安装层事实：没有实例时详情仍可展示安装版本与能力矩阵。
    installed_version: String,
    current_version: Option<String>,
    unbound_events: u64,
    compatibility_rejected_events: u64,
    capability_rejected_events: u64,
    /// 持久 `needs_reconcile` 重试耗尽 / 容量丢弃次数（零正文诊断计数）。
    reconcile_retry_exhausted_events: u64,
    /// 迟到重试复核失败（目标 / 代号 / 兼容性事实已变）次数（零正文）。
    reconcile_retry_stale_events: u64,
    channel_available: bool,
    post_install_result: Option<PostInstallResult>,
}

#[used]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__TEXT,__kaya_obs"))]
static BUNDLED_OBSERVER_SHA256: [u8; 64] =
    bundled_observer_digest_bytes(option_env!("KAYA_OBSERVER_SHA256"));

const fn bundled_observer_digest_bytes(value: Option<&str>) -> [u8; 64] {
    let mut bytes = [0; 64];
    if let Some(digest) = value {
        let digest = digest.as_bytes();
        assert!(digest.len() == bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            bytes[index] = digest[index];
            index += 1;
        }
    }
    bytes
}

fn bundled_observer_digest(bytes: &'static [u8; 64]) -> Option<&'static str> {
    let bytes = std::hint::black_box(bytes);
    (bytes[0] != 0).then(|| std::str::from_utf8(bytes).expect("validated observer bundle digest"))
}

fn helper_artifact(app: &tauri::AppHandle) -> Option<HelperArtifact> {
    let hash = bundled_observer_digest(&BUNDLED_OBSERVER_SHA256)?;
    let version = option_env!("KAYA_OBSERVER_VERSION")?;
    let file = if cfg!(windows) {
        "kaya-agent-observer.exe"
    } else {
        "kaya-agent-observer"
    };
    let source_path = observer_helper_resource_path(app.path().resource_dir().ok(), file)?;
    Some(HelperArtifact {
        source_path,
        sha256: hash.to_owned(),
        version: version.to_owned(),
    })
}

fn observer_helper_resource_path(resource_dir: Option<PathBuf>, file: &str) -> Option<PathBuf> {
    let bundled = resource_dir.map(|directory| directory.join("agent-observation").join(file));
    #[cfg(debug_assertions)]
    let bundled = bundled.filter(|path| path.is_file()).or_else(|| {
        // 隔离开发把 Cargo target 放在 checkout 外，Tauri 可能没有可解析的
        // bundle 资源目录。这时仍可核对仓库内固定来源及构建期摘要。
        Some(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("resources/agent-observation")
                .join(file),
        )
    });
    bundled
}
/// 检测结果连同精确校验入口：安装时不得再从 PATH 换一份安装。
#[derive(Clone)]
struct Detection {
    result: kaya_core::agents::detect::DetectResult,
    invocation: Option<ExactVersionInvocation>,
}
/// 本次解析出的目标，同时携带精确校验入口（不进入任何 DTO）。
struct ResolvedTarget {
    target: ObservationTarget,
    compatibility: ObservationCompatibility,
    validation_invocation: Option<ExactVersionInvocation>,
}

fn detect(agent_id: &str) -> Result<Detection, String> {
    use kaya_core::agents::detect::{find_on_path_in, runtime_path, version_for_binary};
    let catalog = kaya_core::agents::catalog::load_catalog();
    let entry = catalog
        .agents
        .iter()
        .find(|entry| entry.id == agent_id)
        .ok_or("observation_agent_unsupported")?;
    // Use the binary we would actually launch, never a different recognition alias.
    let command = entry.effective_launch_command();
    let binary = crate::agents_tauri::launch_token(&command)
        .and_then(|token| find_on_path_in(token, &runtime_path()));
    let Some(binary) = binary else {
        return Ok(Detection {
            result: kaya_core::agents::detect::DetectResult {
                installed: kaya_core::agents::detect::find_agent_bin(entry).is_some(),
                version: None,
            },
            invocation: None,
        });
    };
    // 同一次 PATH 查找命中同一个 binary：canonical 路径给版本探测，也给官方校验入口。
    // 但 version_for_binary 本身是独立探测，这里的第二次 canonicalize 只是稳定性复核，
    // 二者不构成「共享版本证明」——版本号仍只来自那一次 --version 探测。
    let canonical = binary.canonicalize().ok();
    let version = canonical.as_ref().and_then(|canonical| {
        let version = version_for_binary(entry, canonical)?;
        (binary.canonicalize().ok().as_ref() == Some(canonical)).then_some(version)
    });
    Ok(Detection {
        result: kaya_core::agents::detect::DetectResult {
            installed: true,
            version,
        },
        invocation: canonical.map(|executable| ExactVersionInvocation {
            executable,
            script: None,
        }),
    })
}

/// 生产安装器：只有 Kimi 拿到精确检测入口时才注入官方校验器；其余 Agent 不臆造命令，
/// 未注入的 Kimi 安装由核心以 `observation_config_validator_unavailable` 回滚本次变更。
fn production_installer(
    root: &std::path::Path,
    helper: Option<HelperArtifact>,
    agent_id: &str,
    invocation: Option<&ExactVersionInvocation>,
) -> ObservationInstaller {
    let installer = ObservationInstaller::new(root, helper);
    match (agent_id, invocation) {
        ("kimi-code", Some(invocation)) => {
            let validator: Arc<dyn ConfigValidator> =
                Arc::new(OfficialConfigValidator::new(invocation.clone()));
            installer.with_config_validator(validator)
        }
        _ => installer,
    }
}

fn resolved(
    state: &AgentObservationState,
    agent_id: &str,
    fresh: bool,
) -> Result<ResolvedTarget, String> {
    let config = agent_home(agent_id).map_err(|_| "observation_target_unavailable")?;
    let detected = if fresh {
        let _guard = state.detection_serial.lock();
        let detected = detect(agent_id)?;
        state
            .detections
            .write()
            .insert(agent_id.to_owned(), detected.clone());
        Some(detected)
    } else {
        state.detections.read().get(agent_id).cloned()
    };
    let version = detected
        .as_ref()
        .and_then(|value| value.result.version.as_deref())
        .unwrap_or_default();
    let target = ObservationTarget::resolve(agent_id, version, &config, &state.root)?;
    let compatibility = compatibility_for(
        kaya_core::llm::policy::OsFlavor::current(),
        agent_id,
        detected.as_ref().map(|value| value.result.installed),
    );
    Ok(ResolvedTarget {
        target,
        compatibility,
        validation_invocation: detected.and_then(|value| value.invocation),
    })
}

pub(crate) async fn refresh_detected_agent(app: tauri::AppHandle, agent_id: String) {
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<Arc<AgentObservationState>>();
        let _ = resolved(&state, &agent_id, true);
    })
    .await;
}

fn current_version(state: &AgentObservationState, agent_id: &str) -> Option<String> {
    state
        .detections
        .read()
        .get(agent_id)
        .and_then(|detection| detection.result.version.clone())
}

fn response(
    state: &AgentObservationState,
    installation: ObservationInstallStatus,
) -> ObservationStatus {
    let installed = ObservationInstaller::new(&state.root, None)
        .installed_targets()
        .unwrap_or_default();
    let installed_version = installed
        .iter()
        .find(|t| t.target_id == installation.target_id)
        .map(|t| t.agent_version.clone())
        .unwrap_or_default();
    let current = current_version(state, &installation.agent_id);
    let versions = InstanceVersions {
        current_version: current.clone(),
    };
    // 统一投影：无 Hook 的屏幕实例也在列；旧 native 字段只在真实绑定时出现。
    let instances = state
        .state_projection_snapshots(Some(&installation.agent_id))
        .into_iter()
        .map(|entry| instance_dto(entry, versions.clone()))
        .collect();
    let post_install_result = state
        .install_results
        .read()
        .for_target(&installation.agent_id, &installation.target_id);
    let mut targets = installed
        .into_iter()
        .filter(|t| t.agent_id == installation.agent_id)
        .map(|t| ObservationTargetDto {
            target_id: t.target_id,
            config_location: t.config_location,
        })
        .collect::<Vec<_>>();
    if !targets
        .iter()
        .any(|t| t.target_id == installation.target_id)
    {
        targets.push(ObservationTargetDto {
            target_id: installation.target_id.clone(),
            config_location: installation.config_location.clone(),
        });
    }
    // 计数 / 通道可用性仍来自 Collector；只读锁在投影装配完成后再取，
    // 避免持读锁重入同一 RwLock（writer 排队时会自死锁）。
    let collector = state.collector.read();
    ObservationStatus {
        targets,
        installation: ObservationInstallStatusDto::from(installation),
        instances,
        installed_version,
        current_version: current,
        post_install_result,
        unbound_events: collector.as_ref().map(|c| c.unbound_events()).unwrap_or(0),
        compatibility_rejected_events: collector
            .as_ref()
            .map(|c| c.compatibility_rejected_events())
            .unwrap_or(0),
        capability_rejected_events: collector
            .as_ref()
            .map(|c| c.capability_rejected_events())
            .unwrap_or(0),
        reconcile_retry_exhausted_events: collector
            .as_ref()
            .map(|c| c.reconcile_retry_exhausted_events())
            .unwrap_or(0),
        reconcile_retry_stale_events: collector
            .as_ref()
            .map(|c| c.reconcile_retry_stale_events())
            .unwrap_or(0),
        channel_available: collector.as_ref().is_some_and(|c| c.channel_available()),
    }
}
fn apply_compatibility(
    installation: &mut ObservationInstallStatus,
    compatibility: ObservationCompatibility,
    historical: bool,
) {
    installation.compatibility = compatibility;
    installation.historical_target = historical;
    if historical || compatibility != ObservationCompatibility::Experimental {
        installation.can_enable = false;
        installation.capabilities.clear();
    }
}
/// Kimi 没有精确校验入口时，启用 / 修复必然失败：提前关掉按钮并给出明确原因。
/// 不改版本未知 / 未检测的原因，不改历史目标，也不覆盖已安装实例的运行时原因，
/// 更不覆盖外部编辑 / pending / 冲突的既有原因。
fn apply_validator_availability(
    installation: &mut ObservationInstallStatus,
    invocation: Option<&ExactVersionInvocation>,
) {
    if installation.historical_target
        || installation.compatibility != ObservationCompatibility::Experimental
        || !requires_official_validator(&installation.agent_id)
        || invocation.is_some()
    {
        return;
    }
    installation.can_enable = false;
    if installation.state != ObservationInstallState::Installed
        && installation.reason_code.is_none()
    {
        installation.reason_code = Some(VALIDATOR_UNAVAILABLE.to_owned());
    }
}

/// 变更成功路径与 inspect 共用同一收尾：能力 / 版本门禁与校验器可用性立即生效，
/// 不能等 2 秒轮询自愈；disable 也走这一条。
fn finalize_mutation(
    mut installation: ObservationInstallStatus,
    compatibility: ObservationCompatibility,
    historical: bool,
    invocation: Option<&ExactVersionInvocation>,
) -> ObservationInstallStatus {
    apply_compatibility(&mut installation, compatibility, historical);
    if !historical {
        apply_validator_availability(&mut installation, invocation);
    }
    installation
}

/// 版本号只作诊断：真实安装检测（平台 / descriptor / installed）才是 enable 门禁。
fn installable_after_probe(installation: &ObservationInstallStatus) -> bool {
    installation.compatibility == ObservationCompatibility::Experimental
}

/// 变更入口的零写入预检：Kimi 缺精确入口时直接给固定短码，而不是泛化失败。
fn validator_preflight(
    agent_id: &str,
    invocation: Option<&ExactVersionInvocation>,
) -> Option<&'static str> {
    (requires_official_validator(agent_id) && invocation.is_none()).then_some(VALIDATOR_UNAVAILABLE)
}

async fn inspect(
    app: tauri::AppHandle,
    agent_id: String,
    target_id: Option<String>,
    fresh: bool,
) -> Result<ObservationStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<Arc<AgentObservationState>>();
        let resolved_target = resolved(&state, &agent_id, fresh)?;
        let compatibility = resolved_target.compatibility;
        let mut target = resolved_target.target;
        let installer = ObservationInstaller::new(&state.root, helper_artifact(&app));
        let historical = target_id.as_ref().is_some_and(|id| id != &target.target_id);
        if historical {
            target = installer
                .installed_targets()?
                .into_iter()
                .find(|t| t.agent_id == agent_id && Some(&t.target_id) == target_id.as_ref())
                .ok_or("observation_target_changed")?;
        }
        let mut installation = installer.inspect(&target)?;
        apply_compatibility(&mut installation, compatibility, historical);
        if !historical {
            apply_validator_availability(
                &mut installation,
                resolved_target.validation_invocation.as_ref(),
            );
        }
        Ok(response(&state, installation))
    })
    .await
    .map_err(|_| "observation_operation_failed".to_owned())?
}
#[tauri::command]
pub(crate) async fn agents_observation_get(
    app: tauri::AppHandle,
    agent_id: String,
    target_id: Option<String>,
) -> Result<ObservationStatus, String> {
    inspect(app, agent_id, target_id, false).await
}
#[tauri::command]
pub(crate) async fn agents_observation_check(
    app: tauri::AppHandle,
    agent_id: String,
    target_id: Option<String>,
) -> Result<ObservationStatus, String> {
    inspect(app, agent_id, target_id, true).await
}

async fn mutate(
    app: tauri::AppHandle,
    agent_id: String,
    target_id: String,
    revision: String,
    action: &'static str,
) -> Result<ObservationStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<Arc<AgentObservationState>>();
        let resolved_target = resolved(&state, &agent_id, true)?;
        let compatibility = resolved_target.compatibility;
        if action != "disable" {
            // 只按真实安装 / 平台门禁拒绝；版本未知但已安装仍可进入。
            match compatibility {
                ObservationCompatibility::Experimental => {}
                ObservationCompatibility::PlatformUnsupported => {
                    return Err("observation_platform_unsupported".into());
                }
                ObservationCompatibility::AgentNotDetected
                | ObservationCompatibility::VersionUnknown => {
                    return Err("observation_agent_not_detected".into());
                }
            }
        }
        let mut target = resolved_target.target;
        let historical = target.target_id != target_id;
        if target.target_id != target_id {
            if action != "disable" {
                return Err("observation_target_changed".into());
            }
            target = ObservationInstaller::new(&state.root, None)
                .installed_targets()?
                .into_iter()
                .find(|t| t.agent_id == agent_id && t.target_id == target_id)
                .ok_or("observation_target_changed")?;
        }
        // 零写入预检放在目标校验之后、安装器与任何写之前：历史目标仍报 target_changed。
        if action != "disable" {
            if let Some(error) =
                validator_preflight(&agent_id, resolved_target.validation_invocation.as_ref())
            {
                return Err(error.into());
            }
        }
        if let Some(collector) = state.collector.read().as_ref() {
            collector.invalidate_agent(&agent_id);
        }
        // 生产只在这里注入官方校验器：使用本次检测到的同一 canonical CLI 入口。
        let installer = production_installer(
            &state.root,
            helper_artifact(&app),
            &agent_id,
            resolved_target.validation_invocation.as_ref(),
        );
        let result = match action {
            "enable" => installer.enable(&target, &revision),
            "repair" => installer.repair(&target, &revision),
            "disable" => installer.disable(&target, &revision),
            _ => unreachable!(),
        };
        // Collector 可能启动失败。安装仍须先让写端看到 required，不能因无采集器放行。
        app.state::<crate::pty_tauri::PtyState>()
            .terminal_writers
            .refresh_observation_required_agents(|| {
                kaya_core::agents::observation_install::load_enabled_consent(&state.root)
                    .map(|items| items.into_iter().map(|item| item.agent_id).collect())
                    .map_err(|_| ())
            });
        if let Some(collector) = state.collector.read().as_ref() {
            let _ = collector.refresh_consent();
        }
        // 禁用成功后回收该 agent 已停止采集的 open scope；失败保持记录并跳过，
        // 不阻塞禁用，也不影响手工终端。
        if action == "disable" && result.is_ok() {
            if let Some(collector) = state.collector.read().as_ref() {
                collector.retire_agent_open_scopes(&agent_id);
            }
        }
        result.map(|installation| {
            let installation = finalize_mutation(
                installation,
                compatibility,
                historical,
                resolved_target.validation_invocation.as_ref(),
            );
            response(&state, installation)
        })
    })
    .await
    .map_err(|_| "observation_operation_failed".to_owned())?
}
#[tauri::command]
pub(crate) async fn agents_observation_enable(
    app: tauri::AppHandle,
    agent_id: String,
    target_id: String,
    expected_revision: String,
) -> Result<ObservationStatus, String> {
    mutate(app, agent_id, target_id, expected_revision, "enable").await
}
#[tauri::command]
pub(crate) async fn agents_observation_repair(
    app: tauri::AppHandle,
    agent_id: String,
    target_id: String,
    expected_revision: String,
) -> Result<ObservationStatus, String> {
    mutate(app, agent_id, target_id, expected_revision, "repair").await
}
#[tauri::command]
pub(crate) async fn agents_observation_disable(
    app: tauri::AppHandle,
    agent_id: String,
    target_id: String,
    expected_revision: String,
) -> Result<ObservationStatus, String> {
    mutate(app, agent_id, target_id, expected_revision, "disable").await
}

/// 只由已捕获 opt-in 的同一安装后台任务调用；重新探测完成后的真实目标。
pub(crate) async fn enable_after_agent_install(
    app: tauri::AppHandle,
    intent: CapturedInstallIntent,
) -> Result<(), String> {
    if !app
        .state::<Arc<AgentObservationState>>()
        .install_results
        .read()
        .is_current(&intent.agent_id, &intent.operation_id)
    {
        return Err("observation_install_operation_changed".into());
    }
    let status = inspect(app.clone(), intent.agent_id.clone(), None, true).await?;
    // 版本只作诊断：真实安装检测（平台 / descriptor / installed）才是门禁，
    // 版本未知但已安装仍可进入 enable。
    if !installable_after_probe(&status.installation) {
        return Err("observation_agent_not_detected".into());
    }
    intent.validate_current(
        &status.installation.agent_id,
        &status.installation.target_id,
        &status.installation.revision,
    )?;
    // mutate 再探测目标，installer 同配置锁内复验原 revision，不能晚绑定。
    mutate(
        app,
        intent.agent_id,
        intent.target_id,
        intent.expected_revision,
        "enable",
    )
    .await
    .map(|_| ())
}

#[tauri::command]
pub(crate) async fn agent_automatic_continuation_resume(
    app: tauri::AppHandle,
    scope_id: String,
    expected_revision: String,
    tab_id: String,
    expected_generation: String,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<Arc<AgentObservationState>>();
        let revision = expected_revision
            .parse::<u64>()
            .ok()
            .filter(|value| value.to_string() == expected_revision)
            .ok_or("observation_revision_conflict")?;
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let verify = || -> Result<(), String> {
            let collector = state.collector.read();
            if !collector
                .as_ref()
                .is_some_and(|c| c.verify_scope_binding(&scope_id, &tab_id, &expected_generation))
            {
                return Err("observation_instance_changed".into());
            }
            let catalog = kaya_core::agents::catalog::load_catalog();
            let Some((_, _, fd)) = pty.terminal_writers.handles(&tab_id) else {
                return Err("observation_instance_changed".into());
            };
            let agent = kaya_core::agents::running::foreground_agent_outcome(&fd, &catalog);
            let kaya_core::agents::running::DetectOutcome::Agent(agent) = agent else {
                return Err("observation_instance_changed".into());
            };
            if !kaya_core::llm::control_grants::is_granted(
                &pty.control_grants,
                &tab_id,
                &agent.agent_id,
                agent.pid,
            ) {
                return Err("observation_authorization_required".into());
            }
            Ok(())
        };
        verify()?;
        state
            .fence
            .resume_checked(&scope_id, revision, || verify().is_ok())
            .map_err(|_| "observation_resume_failed".to_owned())?;
        // 人工 resume 只补 known_origin；兼容性仍为 Checking，必须等当前 epoch
        // 的新鲜真实事件（OpenCode 的 ActivityRunning）才能恢复 Stable。
        if let Some(collector) = state.collector.read().as_ref() {
            collector.note_explicit_resume(&scope_id, &tab_id, &expected_generation);
        }
        Ok(())
    })
    .await
    .map_err(|_| "observation_operation_failed".to_owned())?
}

/// 桌面常驻采样与水位通知。WebView 仅按水位读取当前快照。
pub(crate) fn start_observation_feed(app: tauri::AppHandle) {
    use kaya_core::agents::observation::feed::ObservationEvent;

    let state = app.state::<Arc<AgentObservationState>>();
    // 协调初始化失败仍保留连续屏幕观察，Collector 由独立授权路径启用。
    let mut watcher = state.watcher.write();
    if watcher.is_none() {
        *watcher = Some(app.state::<AgentStateRegistry>().inner().clone());
    }
    drop(watcher);
    let feed = state.observation_feed();
    feed.attach_registry(app.state::<AgentStateRegistry>().inner());
    app.state::<crate::pty_tauri::PtyState>()
        .attach_observation_feed(feed.clone());
    let (_, mut receiver) = feed.subscribe();
    let mut stopping = feed.subscribe_shutdown();
    let event_app = app.clone();
    tauri::async_runtime::spawn(async move {
        while !*stopping.borrow() {
            let event = tokio::select! {
                biased;
                _ = stopping.changed() => break,
                event = receiver.recv() => event,
            };
            let (frame, delivery_gap) = match event {
                ObservationEvent::Frame(frame) => (frame, false),
                ObservationEvent::Gap => {
                    let Some(frame) = receiver.recover() else {
                        continue;
                    };
                    (frame, true)
                }
            };
            let _ = event_app.emit(
                "agents:observation-feed",
                feed::FeedCursorDto {
                    epoch: frame.epoch.clone(),
                    revision: frame.revision.to_string(),
                    gap: delivery_gap || frame.gap,
                    invalidated_panes: Vec::new(),
                },
            );
        }
    });
    let catalog = kaya_core::agents::catalog::load_catalog();
    feed.start(move || {
        let state = app.state::<Arc<AgentObservationState>>();
        let pty = app.state::<crate::pty_tauri::PtyState>();
        // 源采样在 feed 发布锁外。先复制监督 pane，进程采样期间不持监督锁。
        if let Some(supervision) =
            app.try_state::<Arc<crate::supervision_tauri::SupervisionState>>()
        {
            let supervised_panes = supervision.authorized_panes();
            state.sample_observations(&pty, &catalog, None, &supervised_panes)
        } else {
            state.sample_for_feed(&pty, &catalog)
        }
    });
}

#[tauri::command]
pub(crate) fn agents_observation_feed_snapshot(app: tauri::AppHandle) -> feed::FeedSnapshotDto {
    let state = app.state::<Arc<AgentObservationState>>();
    feed::FeedSnapshotDto::from_frame(state.observation_feed().snapshot())
}

#[tauri::command]
pub(crate) async fn agents_observation_snapshot(
    app: tauri::AppHandle,
) -> Result<Vec<ObservationInstanceDto>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<Arc<AgentObservationState>>();
        // 快照路径不读安装清单：安装版本只在面板 GET / 变更后可见；当前版本
        // 复用探测缓存，绝不在这里跑 `--version`。
        Ok(state
            .state_projection_snapshots(None)
            .into_iter()
            .map(|entry| {
                let versions = InstanceVersions {
                    current_version: current_version(&state, &entry.agent_id),
                };
                instance_dto(entry, versions)
            })
            .collect())
    })
    .await
    .map_err(|_| "observation_operation_failed".to_owned())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaya_core::agents::observation_install::ObservationInstallState;
    use kaya_core::llm::policy::OsFlavor;

    fn experimental_status() -> ObservationInstallStatus {
        ObservationInstallStatus {
            target_id: "target".into(),
            agent_id: "claude-code".into(),
            agent_version: String::new(),
            config_location: "/tmp/settings.json".into(),
            revision: "0".into(),
            state: ObservationInstallState::NotEnabled,
            support: "experimental".into(),
            compatibility: ObservationCompatibility::Experimental,
            known_good_versions: vec![],
            historical_target: false,
            can_enable: true,
            reason_code: None,
            helper_path: None,
            capabilities: vec!["start".into()],
        }
    }

    fn experimental_status_for(agent_id: &str) -> ObservationInstallStatus {
        let mut status = experimental_status();
        status.agent_id = agent_id.into();
        status
    }

    #[test]
    #[cfg(debug_assertions)]
    fn observer_helper_uses_fixed_dev_source_when_resource_directory_is_missing() {
        let file = "kaya-agent-observer";
        let expected = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("resources/agent-observation")
            .join(file);
        assert_eq!(observer_helper_resource_path(None, file), Some(expected));
    }

    fn kimi_invocation() -> ExactVersionInvocation {
        ExactVersionInvocation {
            executable: PathBuf::from("/opt/kimi/bin/kimi"),
            script: None,
        }
    }

    /// Kimi 没有精确校验入口时不得展示可用的启用按钮，且原因必须明确。
    #[test]
    fn validator_unavailable_disables_enable_and_names_the_reason() {
        let mut unavailable = experimental_status_for("kimi-code");
        apply_compatibility(
            &mut unavailable,
            ObservationCompatibility::Experimental,
            false,
        );
        apply_validator_availability(&mut unavailable, None);
        assert!(!unavailable.can_enable);
        assert_eq!(
            unavailable.reason_code.as_deref(),
            Some("observation_config_validator_unavailable")
        );

        // 有精确入口：原样放行，不制造新原因。
        let mut ready = experimental_status_for("kimi-code");
        apply_validator_availability(&mut ready, Some(&kimi_invocation()));
        assert!(ready.can_enable);
        assert_eq!(ready.reason_code, None);

        // 其他 Agent 不需要官方校验器。
        let mut claude = experimental_status_for("claude-code");
        apply_validator_availability(&mut claude, None);
        assert!(claude.can_enable);
        assert_eq!(claude.reason_code, None);

        // 已安装的运行时原因不被覆盖，但不能再声称可修复。
        let mut installed = experimental_status_for("kimi-code");
        installed.state = ObservationInstallState::Installed;
        installed.reason_code = Some("observation_waiting_new_session".into());
        apply_validator_availability(&mut installed, None);
        assert_eq!(installed.state, ObservationInstallState::Installed);
        assert_eq!(
            installed.reason_code.as_deref(),
            Some("observation_waiting_new_session")
        );
        assert!(!installed.can_enable);

        // 版本未知 / 未检测的原因与历史目标都不改。
        let mut unknown = experimental_status_for("kimi-code");
        apply_compatibility(
            &mut unknown,
            ObservationCompatibility::VersionUnknown,
            false,
        );
        let before = unknown.reason_code.clone();
        apply_validator_availability(&mut unknown, None);
        assert_eq!(unknown.reason_code, before);
        let mut historical = experimental_status_for("kimi-code");
        apply_compatibility(
            &mut historical,
            ObservationCompatibility::Experimental,
            true,
        );
        let before = historical.reason_code.clone();
        apply_validator_availability(&mut historical, None);
        assert_eq!(historical.reason_code, before);
    }

    /// mutate 的预检在安装器之前给出明确短码，而不是泛化失败。
    #[test]
    fn validator_preflight_reports_before_installer_runs() {
        assert_eq!(
            validator_preflight("kimi-code", None).as_deref(),
            Some("observation_config_validator_unavailable")
        );
        assert_eq!(
            validator_preflight("kimi-code", Some(&kimi_invocation())),
            None
        );
        assert_eq!(validator_preflight("claude-code", None), None);
        assert_eq!(validator_preflight("opencode", None), None);
    }

    /// 冷缓存（尚未检测到安装）只能显示版本未知，不能开放启用或能力。
    #[test]
    fn cold_cache_unknown_detection_hides_enable_and_capabilities() {
        let compatibility = compatibility_for(OsFlavor::Macos, "claude-code", None);
        assert_eq!(compatibility, ObservationCompatibility::VersionUnknown);
        let mut cold = experimental_status();
        apply_compatibility(&mut cold, compatibility, false);
        assert!(!cold.can_enable);
        assert!(cold.capabilities.is_empty());
        assert!(!cold.historical_target);
        assert!(
            descriptor_unsupported_capabilities(&cold).is_empty(),
            "冷缓存不得把未检测能力标成 unsupported"
        );

        // 明确已检测并安装后仍按实验接入；未登记版本不参与判定。
        let mut detected = experimental_status();
        apply_compatibility(
            &mut detected,
            compatibility_for(OsFlavor::Macos, "claude-code", Some(true)),
            false,
        );
        assert!(detected.can_enable);
        assert_eq!(detected.capabilities, vec!["start".to_owned()]);
        assert_eq!(
            compatibility_for(OsFlavor::Windows, "claude-code", Some(true)),
            ObservationCompatibility::PlatformUnsupported
        );
        assert_eq!(
            compatibility_for(OsFlavor::Macos, "claude-code", Some(false)),
            ObservationCompatibility::AgentNotDetected
        );
    }

    /// 安装层不支持的能力直接来自 descriptor，冷缓存 / 非实验 / 历史目标留空（保持 unknown）。
    #[test]
    fn install_dto_exposes_descriptor_unsupported_capabilities_only_when_experimental() {
        use kaya_core::agents::observation::{adapters, AgentId};

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("kaya");
        let base = temp.path().join("user");
        std::fs::create_dir_all(&base).unwrap();
        let installer = ObservationInstaller::new(&home, None);

        if cfg!(target_os = "macos") {
            for agent_id in ["claude-code", "codex", "kimi-code", "opencode"] {
                let target = ObservationTarget::resolve(agent_id, "", &base, &home).unwrap();
                let mut status = installer.inspect(&target).unwrap();
                apply_compatibility(&mut status, ObservationCompatibility::Experimental, false);
                let dto = ObservationInstallStatusDto::from(status.clone());
                let value = serde_json::to_value(&dto).unwrap();

                let parsed_agent = AgentId::parse(agent_id).unwrap();
                let expected_unsupported: Vec<String> = ObservationCapability::ALL
                    .into_iter()
                    .filter(|cap| !adapters::capability_supported(parsed_agent, *cap))
                    .map(|cap| {
                        serde_json::to_value(cap)
                            .unwrap()
                            .as_str()
                            .unwrap()
                            .to_owned()
                    })
                    .collect();
                let actual_unsupported: Vec<String> =
                    serde_json::from_value(value["unsupported_capabilities"].clone()).unwrap();
                assert_eq!(actual_unsupported, expected_unsupported, "{agent_id}");
                for cap in &actual_unsupported {
                    assert!(
                        !status.capabilities.contains(cap),
                        "{agent_id}: supported 与 unsupported 不得重叠 ({cap})"
                    );
                }
                assert_eq!(
                    status.capabilities.len() + actual_unsupported.len(),
                    ObservationCapability::ALL.len(),
                    "{agent_id}: 安装层支持与不支持必须覆盖全部能力"
                );
            }
        }

        // 冷缓存 / 平台不支持 / 未检测 / 历史目标均不得输出 unsupported_capabilities。
        for (compat, historical) in [
            (ObservationCompatibility::VersionUnknown, false),
            (ObservationCompatibility::PlatformUnsupported, false),
            (ObservationCompatibility::AgentNotDetected, false),
            (ObservationCompatibility::Experimental, true),
        ] {
            let mut status = experimental_status_for("codex");
            apply_compatibility(&mut status, compat, historical);
            let dto = ObservationInstallStatusDto::from(status);
            let value = serde_json::to_value(&dto).unwrap();
            assert_eq!(value["capabilities"], serde_json::json!([]));
            assert_eq!(value["unsupported_capabilities"], serde_json::json!([]));
        }
    }

    fn snapshot_entry(
        compatibility: BindingCompatibility,
        compatibility_epoch: u64,
    ) -> StateProjectionInstanceSnapshot {
        use kaya_core::agents::observation::{
            BackgroundCompleteness, CapabilityState, NativeActivity, ObservationCapabilities,
            ObservationConfidence, ObservationHealth, ObservationSource, TurnObservation,
        };
        use kaya_core::agents::state_registry::{
            self, new_agent_state_registry, seed, AgentRunState,
        };
        use std::time::SystemTime;
        let mut capability_evidence = BTreeMap::new();
        capability_evidence.insert(
            ObservationCapability::TurnEnd,
            CapabilityEvidenceWire {
                state: CapabilityState::Unsupported,
                last_observed_at_ms: None,
                reason_code: None,
            },
        );
        capability_evidence.insert(
            ObservationCapability::TurnFailure,
            CapabilityEvidenceWire {
                state: CapabilityState::Degraded,
                last_observed_at_ms: None,
                reason_code: Some("invalid_payload".into()),
            },
        );
        let native = ObservationInstanceSnapshot {
            tab_id: "pane".into(),
            agent_id: "codex".into(),
            generation: "42:100".into(),
            native_observation: NativeObservation {
                schema_version: 1,
                activity: NativeActivity::Unknown,
                last_turn_observation: TurnObservation::Unknown,
                current_turn: None,
                native_turn_id: None,
                pending_requests: vec![],
                background_tasks: vec![],
                background_completeness: BackgroundCompleteness::Partial,
                observation_health: ObservationHealth::AwaitingEvent,
                capabilities: ObservationCapabilities {
                    experimental: true,
                    turn_identity: false,
                    permission_resolution: false,
                    input_requests: false,
                    interruption: false,
                    explicit_turn_end: false,
                    background_snapshot: false,
                    heartbeat: false,
                    native_ordering: false,
                    activity_ttl_ms: 30_000,
                },
                capability_evidence,
                observed_at_ms: None,
                source: ObservationSource::NativeHook,
                confidence: ObservationConfidence::Observed,
                tool_failure_count: 0,
            },
            automation_scope: None,
            compatibility,
            compatibility_epoch,
            compatibility_reason: None,
            installed_version: "0.166.0".into(),
            writer_registration: String::new(),
            native_anchor: None,
            consent_current: true,
        };
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "codex",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        {
            let mut map = registry.lock();
            let entry = map.get_mut("pane").unwrap();
            entry.observed_instance_checked = true;
            entry.observed_instance_generation = Some("42:100".into());
            entry.last_observation_at = SystemTime::now();
        }
        fuse_state_projection_snapshots(
            state_registry::snapshot(&registry),
            vec![native],
            None,
            observation_now_ms(),
        )
        .pop()
        .expect("exact identity fuses one screen instance")
    }

    /// 实例 DTO：epoch 十进制字符串、兼容性枚举、能力证据；不带 Instant / 原生 ID。
    #[test]
    fn instance_dto_exposes_compatibility_and_capability_evidence() {
        let epoch = 9_007_199_254_740_993u64;
        let dto = instance_dto(
            snapshot_entry(BindingCompatibility::Checking, epoch),
            InstanceVersions {
                current_version: Some("99.0.0".into()),
            },
        );
        let value = serde_json::to_value(&dto).unwrap();
        assert_eq!(value["compatibility"], "checking");
        assert_eq!(
            value["compatibility_epoch"],
            epoch.to_string(),
            "epoch 必须十进制字符串，不经 JS Number 往返"
        );
        assert_eq!(value["installed_version"], "0.166.0");
        assert_eq!(value["current_version"], "99.0.0");
        assert_eq!(
            value["capability_evidence"]["turn_end"]["state"],
            "unsupported"
        );
        assert_eq!(
            value["capability_evidence"]["turn_failure"]["state"],
            "degraded"
        );
        assert_eq!(
            value["capability_evidence"]["turn_failure"]["reason_code"],
            "invalid_payload"
        );
        assert!(value["native_observation"]["capability_evidence"].is_object());
        // 原始 Instant / 原生 ID / 屏幕内容不得出现在 IPC 载荷里。
        for forbidden in [
            "changed_at",
            "known_origin",
            "executable_stamp",
            "native_session_id",
            "native_request_id",
            "screen",
        ] {
            assert!(value.get(forbidden).is_none(), "{forbidden} 不得进入 DTO");
        }

        // 安装版本来自每绑定 consent；当前版本未知时是 null，绝不用安装版本冒充。
        let unknown = instance_dto(
            snapshot_entry(BindingCompatibility::Stable, 0),
            InstanceVersions::default(),
        );
        let value = serde_json::to_value(&unknown).unwrap();
        assert_eq!(value["installed_version"], "0.166.0");
        assert!(value["current_version"].is_null());
    }

    /// 三个计数各自独立：兼容性拒绝 / 能力拒绝不与未关联事件混用。
    #[test]
    fn status_counts_rejections_separately_from_unbound() {
        let status = ObservationStatus {
            targets: vec![],
            installation: ObservationInstallStatusDto::from(experimental_status()),
            instances: vec![],
            installed_version: "0.166.0".into(),
            current_version: None,
            unbound_events: 1,
            compatibility_rejected_events: 2,
            capability_rejected_events: 3,
            reconcile_retry_exhausted_events: 4,
            reconcile_retry_stale_events: 5,
            channel_available: true,
            post_install_result: None,
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["unbound_events"], 1);
        assert_eq!(value["compatibility_rejected_events"], 2);
        assert_eq!(value["capability_rejected_events"], 3);
        // 重试诊断同样是十进制 snake_case 计数，零正文。
        assert_eq!(value["reconcile_retry_exhausted_events"], 4);
        assert_eq!(value["reconcile_retry_stale_events"], 5);
        // 安装层事实独立于实例存在：无实例也能展示安装版本，当前版本未知。
        assert_eq!(value["installed_version"], "0.166.0");
        assert!(value["current_version"].is_null());
    }

    /// 版本未知但真实安装检测成功仍可 enable；未检测 / 非 macOS 仍拒绝。
    #[test]
    fn unknown_version_but_detected_install_can_enable() {
        let mut detected = experimental_status();
        detected.agent_version = String::new();
        assert_eq!(
            detected.compatibility,
            ObservationCompatibility::Experimental
        );
        assert!(installable_after_probe(&detected), "版本只作诊断");

        let mut missing = experimental_status();
        missing.agent_version = String::new();
        missing.compatibility = ObservationCompatibility::AgentNotDetected;
        assert!(!installable_after_probe(&missing));
        let mut platform = experimental_status();
        platform.compatibility = ObservationCompatibility::PlatformUnsupported;
        assert!(!installable_after_probe(&platform));
    }

    /// 变更成功路径（含 disable）立即应用校验器可用性；既有冲突 / pending 原因保留。
    #[test]
    fn successful_mutation_applies_validator_availability_immediately() {
        let mut disabled = experimental_status_for("kimi-code");
        disabled.state = ObservationInstallState::NotEnabled;
        let finalized = finalize_mutation(
            disabled,
            ObservationCompatibility::Experimental,
            false,
            None,
        );
        assert!(!finalized.can_enable);
        assert_eq!(
            finalized.reason_code.as_deref(),
            Some("observation_config_validator_unavailable")
        );

        for reason in ["observation_external_edit", "observation_pending_recovery"] {
            let mut conflict = experimental_status_for("kimi-code");
            conflict.state = ObservationInstallState::Conflict;
            conflict.reason_code = Some(reason.into());
            let finalized = finalize_mutation(
                conflict,
                ObservationCompatibility::Experimental,
                false,
                None,
            );
            assert!(!finalized.can_enable);
            assert_eq!(
                finalized.reason_code.as_deref(),
                Some(reason),
                "不得用校验器不可用覆盖既有原因"
            );
        }

        let mut ready = experimental_status_for("kimi-code");
        ready.state = ObservationInstallState::NotEnabled;
        let finalized = finalize_mutation(
            ready,
            ObservationCompatibility::Experimental,
            false,
            Some(&kimi_invocation()),
        );
        assert!(finalized.can_enable);
        assert_eq!(finalized.reason_code, None);
    }
}

#[cfg(test)]
mod validator_wiring_tests {
    use super::*;
    use kaya_core::agents::observation_install::ObservationInstallState;
    use std::path::Path;

    /// `sha256("test helper")` 的固定常量；测试不引入哈希依赖。
    const HELPER_SHA256: &str = "4654b19066a760b87db054d08c230e18f39519145a62ef35103a5e6f166d5871";

    #[cfg(unix)]
    fn write_executable(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn helper_artifact(dir: &Path) -> HelperArtifact {
        let source_path = dir.join("helper");
        std::fs::write(&source_path, b"test helper").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&source_path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        HelperArtifact {
            source_path,
            sha256: HELPER_SHA256.into(),
            version: "1".into(),
        }
    }

    /// 生产注入只在 Kimi 有精确入口时发生；其他 Agent 与缺入口的 Kimi 不注入。
    #[cfg(unix)]
    #[test]
    fn production_installer_injects_official_validator_only_for_detected_kimi() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("kimi");
        write_executable(&script, "#!/bin/sh\nexit 0\n");
        let invocation = ExactVersionInvocation {
            executable: script,
            script: None,
        };
        let kimi = production_installer(
            temp.path(),
            Some(helper_artifact(temp.path())),
            "kimi-code",
            Some(&invocation),
        );
        assert!(kimi.has_config_validator());
        for agent in ["claude-code", "codex", "opencode"] {
            assert!(
                !production_installer(temp.path(), None, agent, Some(&invocation))
                    .has_config_validator()
            );
        }
        assert!(
            !production_installer(temp.path(), None, "kimi-code", None).has_config_validator(),
            "缺精确入口的 Kimi 不注入，安装时由核心回滚"
        );
    }

    /// 注入的官方校验器真实执行：失败即固定短码回滚，本次配置与同意都不留存。
    /// 这里只断言失败方向（启动失败 / 超时 / 非零退出同码），避免依赖 1s 上限；
    /// 成功方向的 argv/环境证明在 kaya-core 用显式超时锁定。
    #[cfg(unix)]
    #[test]
    fn production_installer_runs_official_validator_transactionally() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("user");
        std::fs::create_dir_all(&base).unwrap();
        let home = temp.path().join("kaya");
        let script = temp.path().join("kimi-reject");
        write_executable(&script, "#!/bin/sh\nprintf 'SECRET\\n'\nexit 1\n");
        let target = ObservationTarget::resolve("kimi-code", "2.6.1", &base, &home).unwrap();
        let installer = production_installer(
            &home,
            Some(helper_artifact(temp.path())),
            "kimi-code",
            Some(&ExactVersionInvocation {
                executable: script,
                script: None,
            }),
        );
        assert_eq!(
            installer.enable(&target, "0").unwrap_err(),
            "observation_config_validation_failed",
            "注入的校验器必须真实执行，而不是被忽略成 Noop"
        );
        assert!(!base.join("config.toml").exists(), "本次写入的配置必须回滚");
        assert!(
            kaya_core::agents::observation_install::load_enabled_consent(&home)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            installer.inspect(&target).unwrap().state,
            ObservationInstallState::NotEnabled
        );
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    use kaya_core::agents::observation::{
        BackgroundCompleteness, NativeActivity, ObservationConfidence, ObservationHealth,
        ObservationSource, TurnObservation,
    };
    use kaya_core::agents::state_projection::{EvidenceHealth, ProjectedActivity, ScreenActivity};
    use kaya_core::agents::state_registry::{
        self, new_agent_state_registry, seed, AgentRunState, AgentStateRegistry,
    };
    use kaya_core::coordination::model::{AgentInstanceKey, Fact, FactConfidence};
    use kaya_core::pty::pane_writer::PaneWriteDomain;
    use kaya_core::pty::writer_store::{FgDetectFd, WriterEntry};
    use std::io::Write;
    use std::sync::atomic::AtomicBool;
    use std::time::{SystemTime, UNIX_EPOCH};

    // ── 统一状态投影 IPC（Task 4） ────────────────────────────────────────

    fn projection_test_now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    /// watcher 侧一份已完成身份对账、屏幕新鲜的实例。
    fn screen_entry(
        registry: &AgentStateRegistry,
        pane: &str,
        agent: &str,
        state: AgentRunState,
        generation: &str,
    ) {
        seed(registry, pane, agent, state, String::new(), vec![], None);
        let mut map = registry.lock();
        let entry = map.get_mut(pane).expect("seeded entry");
        entry.observed_instance_checked = true;
        entry.observed_instance_generation = Some(generation.to_owned());
        entry.last_observation_at = SystemTime::now();
        // 结构化屏幕观察(Task 3/4):投影只认观察,不认 run state 粗映射。
        // Exited 条目不带观察(注册表退出路径恒清观察;融合层也跳过
        // Exited 条目)—— 避免不可能的组合出现在夹具里。
        entry.screen_observation = (state != AgentRunState::Exited).then(|| {
            kaya_core::pty::interaction_watch::ScreenObservation {
                activity: match state {
                    AgentRunState::Busy => ScreenActivity::Active,
                    AgentRunState::Idle => ScreenActivity::IdleCandidate,
                    AgentRunState::Waiting => ScreenActivity::Waiting,
                    AgentRunState::Running | AgentRunState::Exited => ScreenActivity::Unknown,
                },
                input_state: kaya_core::pty::interaction_watch::InputState::Unknown,
                captured_at: std::time::Instant::now(),
                frame_fingerprint: format!("projection-test-{pane}"),
                resize_generation: 0,
            }
        });
    }

    /// 一份原生绑定快照；只有与其他来源逐字同身份时才允许融合。
    fn native_entry(
        pane: &str,
        agent: &str,
        generation: &str,
        activity: NativeActivity,
        health: ObservationHealth,
        compatibility: BindingCompatibility,
        compatibility_epoch: u64,
    ) -> crate::agent_observation_tauri::ObservationInstanceSnapshot {
        crate::agent_observation_tauri::ObservationInstanceSnapshot {
            tab_id: pane.into(),
            agent_id: agent.into(),
            generation: generation.into(),
            native_observation: NativeObservation {
                schema_version: 1,
                activity,
                last_turn_observation: TurnObservation::Unknown,
                current_turn: None,
                native_turn_id: None,
                pending_requests: vec![],
                background_tasks: vec![],
                background_completeness: BackgroundCompleteness::Partial,
                observation_health: health,
                capabilities: kaya_core::agents::observation::ObservationCapabilities {
                    experimental: true,
                    turn_identity: false,
                    permission_resolution: false,
                    input_requests: false,
                    interruption: false,
                    explicit_turn_end: false,
                    background_snapshot: false,
                    heartbeat: false,
                    native_ordering: false,
                    activity_ttl_ms: 30_000,
                },
                capability_evidence: BTreeMap::new(),
                observed_at_ms: Some(1),
                source: ObservationSource::NativeHook,
                confidence: ObservationConfidence::Observed,
                tool_failure_count: 0,
            },
            automation_scope: None,
            compatibility,
            compatibility_epoch,
            compatibility_reason: None,
            installed_version: "1.0.0".into(),
            writer_registration: String::new(),
            native_anchor: None,
            consent_current: true,
        }
    }

    fn test_state(
        writers: kaya_core::pty::TerminalWriterStore,
        watcher: AgentStateRegistry,
    ) -> AgentObservationState {
        AgentObservationState {
            root: PathBuf::new(),
            epoch: "task-4-test".into(),
            fence: Arc::new(AutomaticContinuationFence::unavailable()),
            collector: parking_lot::RwLock::new(None),
            install_results: Default::default(),
            detections: Default::default(),
            detection_serial: Default::default(),
            writers: parking_lot::RwLock::new(Some(writers)),
            watcher: parking_lot::RwLock::new(Some(watcher)),
            device_id: Default::default(),
            feed: Arc::new(feed::AgentObservationFeed::new("task-4-test")),
        }
    }

    #[test]
    fn feed_sample_with_missing_pty_keeps_the_instance_unknown() {
        let watcher = new_agent_state_registry();
        screen_entry(
            &watcher,
            "pane",
            "claude-code",
            AgentRunState::Busy,
            "12:34",
        );
        let state = test_state(kaya_core::pty::TerminalWriterStore::new(), watcher);
        let sampled = state.sample_for_feed(
            &crate::pty_tauri::PtyState::default(),
            &kaya_core::agents::catalog::load_catalog_from(None),
        );
        assert!(sampled.initialized);
        assert_eq!(sampled.instances.len(), 1);
        assert_eq!(sampled.instances[0].pane_id, "pane");
        assert!(sampled.instances[0].projection.is_none());
        assert!(sampled.instances[0].anchor.is_none());
    }

    #[test]
    fn feed_keeps_native_status_when_extra_cli_sampling_fails_or_is_unstable() {
        use crate::pty_tauri::PtyObservationIdentity;
        use feed::CliProcessEvidence::{NotRequested, Unproven, Verified};
        use kaya_core::agents::instance::InstanceIdentity;
        use std::cell::RefCell;

        let watcher = new_agent_state_registry();
        screen_entry(&watcher, "pane", "codex", AgentRunState::Running, "42:100");
        let writers = TerminalWriterStore::new();
        let domain = PaneWriteDomain::new();
        let writer_registration = domain.registration_id().to_owned();
        watcher.lock().get_mut("pane").unwrap().screen_writer_epoch =
            Some(writer_registration.clone());
        writers.insert(
            "pane".into(),
            WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(Box::new(std::io::sink()))),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: FgDetectFd::for_test(),
                domain,
            },
        );
        let state = test_state(writers, watcher);
        let pty = PtyObservationIdentity {
            session_id: "pty".into(),
            writer_registration,
        };
        let mut native = native_entry(
            "pane",
            "codex",
            "42:100",
            NativeActivity::Running,
            ObservationHealth::Observed,
            BindingCompatibility::Stable,
            7,
        );
        native.writer_registration = pty.writer_registration.clone();
        let native_anchor = crate::agent_observation_tauri::NativeObservationAnchor {
            collector_epoch: "collector".into(),
            binding_epoch: "binding".into(),
            consent_revision: 3,
            collection_epoch: 4,
            compatibility_epoch: 7,
        };
        native.native_anchor = Some(native_anchor.clone());
        let exact = Verified(InstanceIdentity {
            pid: 43,
            started_at: 101,
        });
        let replacement = Verified(InstanceIdentity {
            pid: 44,
            started_at: 102,
        });
        for (samples, expected) in [
            ([NotRequested, NotRequested], NotRequested),
            ([Unproven, exact], Unproven),
            ([exact, Unproven], Unproven),
            ([exact, replacement], Unproven),
            ([exact, exact], exact),
        ] {
            let cli_samples = RefCell::new(samples.into_iter());
            let sampled = state.sample_observation_rows(
                None,
                |pane, agent| {
                    assert_eq!((pane, agent), ("pane", "codex"));
                    Some(PaneIdentitySample {
                        pty: pty.clone(),
                        generation: "42:100".into(),
                        cli_process: cli_samples.borrow_mut().next().unwrap(),
                    })
                },
                |_| vec![native.clone()],
            );
            let row = &sampled.instances[0];
            assert_eq!(row.session_id.as_deref(), Some("pty"), "{samples:?}");
            let anchor = row.anchor.as_ref().unwrap();
            assert_eq!(anchor.cli_process, expected);
            assert_eq!(anchor.native.as_ref(), Some(&native_anchor));
            let wire = serde_json::to_value(row).unwrap();
            assert_eq!(wire["projection"]["activity"]["effective_value"], "running");
            assert_eq!(wire["projection"]["activity"]["source"], "native_hook");
            assert_eq!(wire["projection"]["channel_health"]["native_hook"], "fresh");
            assert!(wire.get("anchor").is_none());
        }
    }

    /// 没有 Hook 绑定的屏幕实例也必须出现：schema=1、屏幕活动 + 屏幕通道健康、
    /// `native_observation` 缺省，且不伪造 compatibility / Stable。
    #[test]
    fn screen_only_instance_projects_without_native_facts() {
        let registry = new_agent_state_registry();
        screen_entry(&registry, "pane", "codex", AgentRunState::Idle, "1:100");
        let fused = fuse_state_projection_snapshots(
            state_registry::snapshot(&registry),
            Vec::new(),
            None,
            projection_test_now_ms(),
        );
        assert_eq!(fused.len(), 1);
        let dto = instance_dto(
            fused.into_iter().next().unwrap(),
            InstanceVersions::default(),
        );
        let value = serde_json::to_value(&dto).unwrap();
        assert_eq!(value["state_projection_schema"], 1);
        assert!(
            value.get("native_observation").is_none(),
            "屏幕实例不得伪造旧 native wire"
        );
        assert!(value.get("compatibility").is_none(), "无绑定不猜 Stable");
        assert!(value.get("compatibility_epoch").is_none());
        let projection = &value["state_projection"];
        assert_eq!(projection["activity"]["screen_activity"], "idle_candidate");
        assert_eq!(projection["activity"]["effective_value"], "idle_candidate");
        assert_eq!(projection["activity"]["source"], "screen");
        assert!(projection["activity"]["native_activity"].is_null());
        assert_eq!(projection["channel_health"]["screen"], "fresh");
        assert_eq!(projection["channel_health"]["native_hook"], "unknown");
        assert!(projection.get("compatibility").is_none());
        assert_eq!(projection["identity"]["agent_id"], "codex");
        assert_eq!(projection["identity"]["pane_id"], "pane");
        assert_eq!(projection["identity"]["generation"], "1:100");
        assert!(projection["identity"].get("writer_epoch").is_none());
        // 没有原生证据的屏幕实例不能凭空建立原生回合 / 等待事实。
        assert_eq!(projection["turn"], "unknown");
        assert_eq!(projection["pending"]["permission"]["count"], 0);
        assert_eq!(projection["pending"]["input"]["count"], 0);
        assert_eq!(projection["pending"]["permission"]["state"], "unknown");
    }

    /// 同 pane + 同 agent + 同代际才能融合原生事实与兼容性证据。
    #[test]
    fn exact_identity_fuses_native_and_compatibility() {
        let registry = new_agent_state_registry();
        screen_entry(&registry, "pane", "codex", AgentRunState::Busy, "42:100");
        let native = native_entry(
            "pane",
            "codex",
            "42:100",
            NativeActivity::Running,
            ObservationHealth::Observed,
            BindingCompatibility::Stable,
            7,
        );
        let fused = fuse_state_projection_snapshots(
            state_registry::snapshot(&registry),
            vec![native],
            None,
            projection_test_now_ms(),
        );
        assert_eq!(fused.len(), 1);
        let entry = &fused[0];
        assert!(entry.native_observation.is_some());
        assert_eq!(entry.compatibility, Some(BindingCompatibility::Stable));
        assert_eq!(entry.compatibility_epoch, Some(7));
        assert_eq!(entry.state_projection.identity.writer_epoch, None);
        assert_eq!(
            entry.state_projection.activity.native_activity,
            Some(NativeActivity::Running)
        );
        assert_eq!(
            entry.state_projection.activity.effective_value,
            ProjectedActivity::Running
        );
        assert_eq!(
            entry.state_projection.activity.source,
            Some(kaya_core::agents::state_projection::ProjectionSource::NativeHook)
        );
        assert_eq!(
            entry.state_projection.channel_health.native_hook,
            EvidenceHealth::Fresh
        );
        let dto = instance_dto(entry.clone(), InstanceVersions::default());
        let value = serde_json::to_value(&dto).unwrap();
        assert_eq!(value["compatibility"], "stable");
        assert_eq!(value["compatibility_epoch"], "7");
        assert_eq!(
            value["state_projection"]["compatibility"]["compatibility_epoch"],
            "7"
        );
    }

    /// 代际不同（或 pane / agent 不同）时绝不拼接原生事实。
    #[test]
    fn wrong_generation_never_fuses_native_facts() {
        let registry = new_agent_state_registry();
        screen_entry(&registry, "pane", "codex", AgentRunState::Idle, "43:100");
        let native = native_entry(
            "pane",
            "codex",
            "42:100",
            NativeActivity::Running,
            ObservationHealth::Observed,
            BindingCompatibility::Stable,
            7,
        );
        let fused = fuse_state_projection_snapshots(
            state_registry::snapshot(&registry),
            vec![native],
            None,
            projection_test_now_ms(),
        );
        assert_eq!(fused.len(), 1);
        let entry = &fused[0];
        assert!(entry.native_observation.is_none());
        assert!(entry.compatibility.is_none());
        assert!(entry.compatibility_epoch.is_none());
        assert!(entry.state_projection.activity.native_activity.is_none());
        assert_eq!(
            entry.state_projection.activity.effective_value,
            ProjectedActivity::IdleCandidate
        );
        assert_eq!(
            entry.state_projection.channel_health.native_hook,
            EvidenceHealth::Unknown
        );
        let dto = instance_dto(entry.clone(), InstanceVersions::default());
        let value = serde_json::to_value(&dto).unwrap();
        assert!(value.get("native_observation").is_none());
        assert!(value.get("compatibility").is_none());
        assert!(value["state_projection"].get("compatibility").is_none());
        // pane 不同也不融合。
        let mismatched = native_entry(
            "other-pane",
            "codex",
            "43:100",
            NativeActivity::Running,
            ObservationHealth::Observed,
            BindingCompatibility::Stable,
            7,
        );
        let fused = fuse_state_projection_snapshots(
            state_registry::snapshot(&registry),
            vec![mismatched],
            None,
            projection_test_now_ms(),
        );
        assert!(fused[0].native_observation.is_none());
    }

    /// collector 不可用（无原生绑定）仍由 watcher 投影屏幕实例；start 也必须在
    /// 启动 Collector 之前保留同一个 registry / writer store 句柄。
    #[test]
    fn collector_unavailable_still_projects_screen_and_start_retains_handles() {
        let watcher = new_agent_state_registry();
        screen_entry(&watcher, "pane", "codex", AgentRunState::Waiting, "1:100");
        let state = test_state(kaya_core::pty::TerminalWriterStore::new(), watcher.clone());
        assert!(state.collector.read().is_none());
        let entries = state.state_projection_snapshots(None);
        assert_eq!(entries.len(), 1);
        assert!(entries[0].native_observation.is_none());
        assert_eq!(
            entries[0].state_projection.identity.generation.as_deref(),
            Some("1:100")
        );
        assert_eq!(
            entries[0].state_projection.activity.screen_activity,
            ScreenActivity::Waiting
        );
        // `projection()` 只返回逐字同身份的投影。
        let key = AgentInstanceKey {
            device_id: "device".into(),
            pane_id: "pane".into(),
            agent_id: "codex".into(),
            generation: "1:100".into(),
            native_session_id: None,
        };
        assert!(state.projection(&key).is_some());
        let stale_key = AgentInstanceKey {
            generation: "2:200".into(),
            ..key.clone()
        };
        assert!(state.projection(&stale_key).is_none());

        // start 即使在建 Collector 前失败 / 提前返回，也保留同一句柄。
        let writers = kaya_core::pty::TerminalWriterStore::new();
        let fresh = test_state(
            kaya_core::pty::TerminalWriterStore::new(),
            new_agent_state_registry(),
        );
        fresh.start("device".into(), writers.clone(), watcher.clone());
        assert!(fresh.collector.read().is_none());
        assert!(fresh.writers.read().is_some());
        assert!(fresh.watcher.read().is_some());
        assert_eq!(fresh.state_projection_snapshots(None).len(), 1);
    }

    /// writer_epoch 只来自当前写域，原样传字符串，绝不解析成数字。
    #[test]
    fn writer_epoch_comes_from_current_write_domain_only() {
        let registry = new_agent_state_registry();
        screen_entry(&registry, "pane", "codex", AgentRunState::Idle, "1:100");
        let writers = kaya_core::pty::TerminalWriterStore::new();
        let domain = PaneWriteDomain::new();
        let raw: Box<dyn Write + Send> = Box::new(std::io::sink());
        writers.insert(
            "pane".into(),
            WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(raw)),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: FgDetectFd::for_test(),
                domain: domain.clone(),
            },
        );
        let fused = fuse_state_projection_snapshots(
            state_registry::snapshot(&registry),
            Vec::new(),
            Some(&writers),
            projection_test_now_ms(),
        );
        assert_eq!(
            fused[0].state_projection.identity.writer_epoch.as_deref(),
            Some(domain.registration_id())
        );
        let dto = instance_dto(
            fused.into_iter().next().unwrap(),
            InstanceVersions::default(),
        );
        let value = serde_json::to_value(&dto).unwrap();
        assert_eq!(
            value["state_projection"]["identity"]["writer_epoch"],
            domain.registration_id()
        );
        // 没有该 pane 的当前写域 = 缺证据，不发明编号。
        let empty = kaya_core::pty::TerminalWriterStore::new();
        let fused = fuse_state_projection_snapshots(
            state_registry::snapshot(&registry),
            Vec::new(),
            Some(&empty),
            projection_test_now_ms(),
        );
        assert_eq!(fused[0].state_projection.identity.writer_epoch, None);
    }

    #[test]
    fn revoked_observation_only_shows_same_writer_recovery_scope() {
        use kaya_core::agents::observation::{
            AutomationScopeState, FenceReason, ScopeIdentity, ScopeSnapshot,
        };

        let registry = new_agent_state_registry();
        screen_entry(&registry, "pane", "codex", AgentRunState::Idle, "42:100");
        let writers = TerminalWriterStore::new();
        let domain = PaneWriteDomain::new();
        writers.insert(
            "pane".into(),
            WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(Box::new(std::io::sink()))),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: FgDetectFd::for_test(),
                domain: domain.clone(),
            },
        );

        let snapshot = |state, generation: &str, writer: &str| {
            let mut native = native_entry(
                "pane",
                "codex",
                generation,
                NativeActivity::Running,
                ObservationHealth::Observed,
                BindingCompatibility::Stable,
                7,
            );
            native.consent_current = false;
            native.writer_registration = writer.to_owned();
            native.automation_scope = Some(ScopeSnapshot {
                scope_id: "scope-test".into(),
                revision: 11,
                state,
                reason: FenceReason::ObservationUnknown,
                identity: ScopeIdentity::new(
                    "device",
                    "boot",
                    "installation",
                    42,
                    100,
                    "pane",
                    generation,
                    writer,
                    "pty",
                )
                .unwrap(),
                collector_epoch_digest: "epoch-test".into(),
            });
            let fused = fuse_state_projection_snapshots(
                state_registry::snapshot(&registry),
                vec![native],
                Some(&writers),
                projection_test_now_ms(),
            );
            let dto = instance_dto(
                fused.into_iter().next().unwrap(),
                InstanceVersions::default(),
            );
            serde_json::to_value(dto).unwrap()
        };

        for (state, wire) in [
            (AutomationScopeState::Paused, "paused"),
            (AutomationScopeState::NeedsReconcile, "needs_reconcile"),
        ] {
            let value = snapshot(state, "42:100", domain.registration_id());
            assert_eq!(value["automation_scope"]["state"], wire);
            assert_eq!(value["automation_scope"]["scope_id"], "scope-test");
            assert_eq!(value["automation_scope"]["revision"], "11");
            assert!(value.get("native_observation").is_none());
            assert!(value.get("compatibility").is_none());
        }

        for (state, generation, writer) in [
            (
                AutomationScopeState::Open,
                "42:100",
                domain.registration_id(),
            ),
            (AutomationScopeState::Paused, "42:100", "previous-writer"),
            (
                AutomationScopeState::Paused,
                "41:100",
                domain.registration_id(),
            ),
        ] {
            let value = snapshot(state, generation, writer);
            assert!(value.get("automation_scope").is_none());
            assert!(value.get("native_observation").is_none());
        }
    }

    /// IPC 出口再次 Strict scrub；prompt / screen_tail / 工具正文 / 原生 ID
    /// 绝不进入 state_projection。
    #[test]
    fn ipc_export_strict_scrubs_runtime_values_and_omits_raw_input() {
        let registry = new_agent_state_registry();
        screen_entry(&registry, "pane", "codex", AgentRunState::Busy, "1:100");
        {
            let mut map = registry.lock();
            let entry = map.get_mut("pane").unwrap();
            entry.excerpt =
                "prompt=SECRETVALUE tool_input=SECRETVALUE screen_tail=SECRETVALUE".into();
            let deadline = chrono::Utc::now() + chrono::Duration::seconds(15);
            entry.coordination_facts.actual_model = Some(Fact {
                value: "Authorization: Bearer SECRETVALUE12345678".into(),
                source: "screen".into(),
                observed_at: chrono::Utc::now(),
                generation: Some("1:100".into()),
                confidence: FactConfidence::Observed,
                stale_after: Some(deadline),
            });
            entry.coordination_facts.actual_context_pct = Some(Fact {
                value: 42,
                source: "screen".into(),
                observed_at: chrono::Utc::now(),
                generation: Some("1:100".into()),
                confidence: FactConfidence::Observed,
                stale_after: Some(deadline),
            });
            entry.coordination_facts.actual_context_detail = Some(Fact {
                value: "api_key=SECRETVALUE12345678".into(),
                source: "screen".into(),
                observed_at: chrono::Utc::now(),
                generation: Some("1:100".into()),
                confidence: FactConfidence::Observed,
                stale_after: Some(deadline),
            });
        }
        let fused = fuse_state_projection_snapshots(
            state_registry::snapshot(&registry),
            Vec::new(),
            None,
            projection_test_now_ms(),
        );
        let dto = instance_dto(
            fused.into_iter().next().unwrap(),
            InstanceVersions::default(),
        );
        let value = serde_json::to_value(&dto).unwrap();
        let projection = &value["state_projection"];
        assert_eq!(projection["runtime"]["model"]["state"], "known");
        assert_eq!(projection["runtime"]["context"]["value"]["pct"], 42);
        assert!(
            !projection.to_string().contains("SECRETVALUE"),
            "Strict scrub 必须在 IPC 出口再执行一次: {projection}"
        );
        for forbidden in [
            "prompt",
            "screen_tail",
            "tool_input",
            "tool_output",
            "native_turn_id",
            "native_request_id",
            "env",
            "excerpt",
        ] {
            assert!(
                projection.get(forbidden).is_none(),
                "{forbidden} 不得进入 state_projection"
            );
        }
    }

    /// 已退出实例不作为「当前」事实出现在统一投影里。
    #[test]
    fn exited_entries_are_skipped() {
        let registry = new_agent_state_registry();
        screen_entry(&registry, "pane", "codex", AgentRunState::Exited, "1:100");
        let fused = fuse_state_projection_snapshots(
            state_registry::snapshot(&registry),
            Vec::new(),
            None,
            projection_test_now_ms(),
        );
        assert!(fused.is_empty());
    }
}
