//! dev-only 嵌入式 WebDriver(Task 1,设计 §5.1):仅在完整 isolated
//! 身份(isolated-test feature + debug 构建 + manifest + profile / home
//! 一致性,与 secrets 后端同一道 `in_memory_backend_allowed` 身份闸)下
//! 注册官方 `tauri-plugin-wdio-webdriver` 1.5.1。插件自身的
//! permissions/default.toml 为空 —— 零 IPC 权限,不增加 capability,
//! 不打开 withGlobalTauri。
//!
//! 端口红线:插件自带的回退默认端口(4445)永不使用。端口只来自
//! supervisor 经 `TAURI_WEBDRIVER_PORT` 交接的动态端口;缺省或非法即
//! 不注册(fail-closed),绝不在共享默认端口上静默起服务。插件 server
//! 绑定失败自身只打 tracing 错误,不拦启动 —— supervisor 侧的
//! `waitForWebDriver` 健康检查超时即 `startup_failed`,不自动回退。

/// 交接端口的解析核心(纯函数,测试与 `handoff_port_from_env` 共用):
/// 必须是 1..=65535 的十进制整数;其余一律 None。
fn parse_handoff_port(raw: &str) -> Option<u16> {
    raw.parse::<u16>().ok().filter(|port| *port > 0)
}

/// supervisor 交接端口的唯一读取入口。环境变量名直接用插件的
/// `PORT_ENV_VAR` 常量,不在本地复述字符串(防名字漂移)。
pub(crate) fn handoff_port_from_env() -> Option<u16> {
    std::env::var(tauri_plugin_wdio_webdriver::PORT_ENV_VAR)
        .ok()
        .and_then(|raw| parse_handoff_port(&raw))
}

pub(crate) fn gate_for_identifier(identifier: &str) -> crate::isolated_test::BackendIdentityGate {
    let mut gate = crate::isolated_test::current_gate();
    gate.profile = crate::auth_region::worktree_profile_id(identifier).map(str::to_string);
    gate.staging = crate::auth_region::staging_from_identifier(identifier);
    gate
}

/// 在全部插件初始化完成后的应用 setup 中注册,不能在插件 setup 内嵌套注册。
/// 身份非法或缺少交接端口即启动失败,不创建 listener。
pub(crate) fn init_if_allowed<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<(), Box<dyn std::error::Error>> {
    let gate = gate_for_identifier(&app.config().identifier);
    if !gate.manifest_env_present {
        return Ok(());
    }
    if !crate::isolated_test::in_memory_backend_allowed(&gate) {
        return Err("verify_webdriver_forbidden: invalid isolated identity".into());
    }
    let port = handoff_port_from_env()
        .ok_or("verify_webdriver_unavailable: missing TAURI_WEBDRIVER_PORT")?;
    eprintln!("[verify-webdriver] 嵌入式 WebDriver 将由 supervisor 在 127.0.0.1:{port} 健康检查");
    app.plugin(tauri_plugin_wdio_webdriver::init_with_port(port))?;
    let window = tauri::Manager::get_webview_window(app, "main")
        .ok_or("verify_window_unavailable: main window missing")?;
    window.set_focus()?;
    Ok(())
}

type ComposerBinding<'a> = Option<(&'a str, &'a str, &'a str, &'a str)>;

pub(crate) fn composer_binding_stable(
    agent: &str,
    generation: &str,
    session: &str,
    before: ComposerBinding<'_>,
    after: ComposerBinding<'_>,
) -> bool {
    match (before, after) {
        (Some(first), Some(second)) => {
            first == second
                && first.0 == agent
                && first.1 == generation
                && first.2 == session
                && !first.3.is_empty()
        }
        _ => false,
    }
}

fn composer_frame_ready(
    watcher: &kaya_core::pty::interaction_watch::InteractionWatcher,
    agent: &str,
    frame: &kaya_core::pty::screen_frame::ScreenFrame,
) -> bool {
    use kaya_core::pty::interaction_watch::InputState;
    watcher.is_idle(agent, frame)
        && watcher.input_state(agent, frame) == InputState::Empty
        && watcher.active_dialog(agent, frame).is_none()
        && !watcher.waiting_region_unknown(agent, frame)
        && !watcher.busy_region_unknown(agent, frame)
}

/// 仅隔离验收注册；当帧输入区域、前后台实例和 PTY 均可确证才返回 true。
/// 不返回屏幕正文、指纹或任意自由文本，也不对 PTY 写入。
#[tauri::command]
pub(crate) async fn verify_composer_ready<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
) -> bool {
    use tauri::Manager;
    if !crate::isolated_test::in_memory_backend_allowed(&gate_for_identifier(
        &app.config().identifier,
    )) || !["kimi-code", "codex", "claude-code", "opencode"].contains(&agent_id.as_str())
        || [&tab_id, &expected_generation, &expected_session]
            .iter()
            .any(|value| value.is_empty() || value.len() > 128)
    {
        return false;
    }
    let task = tauri::async_runtime::spawn_blocking(move || {
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let catalog = kaya_core::agents::catalog::load_catalog();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let before_pty = pty.observation_identity(&tab_id)?;
        let before_instance = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &tab_id,
            &catalog,
            deadline,
        )
        .ok()?;
        let entry = kaya_core::pty::history::get_history_entry(&pty.terminal_history, &tab_id)?;
        let grid = entry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .live_grid_handle()?;
        let frame = grid.lock().observation_frame(std::time::Instant::now());
        let watcher = kaya_core::pty::interaction_watch::InteractionWatcher::new(&catalog).0;
        let ready = composer_frame_ready(&watcher, &agent_id, &frame);
        let after_instance = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &tab_id,
            &catalog,
            deadline,
        )
        .ok()?;
        let after_pty = pty.observation_identity(&tab_id)?;
        let after_entry =
            kaya_core::pty::history::get_history_entry(&pty.terminal_history, &tab_id)?;
        Some(
            ready
                && std::sync::Arc::ptr_eq(&entry, &after_entry)
                && composer_binding_stable(
                    &agent_id,
                    &expected_generation,
                    &expected_session,
                    Some((
                        &before_instance.agent_id,
                        &before_instance.generation,
                        &before_pty.session_id,
                        &before_pty.writer_registration,
                    )),
                    Some((
                        &after_instance.agent_id,
                        &after_instance.generation,
                        &after_pty.session_id,
                        &after_pty.writer_registration,
                    )),
                ),
        )
    });
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(5), task).await,
        Ok(Ok(Some(true)))
    )
}

/// 仅隔离验收：返回同一 PTY 写域的不透明注册票，不返回终端内容。
#[tauri::command]
pub(crate) async fn verify_native_wait_anchor<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
) -> Option<String> {
    use tauri::Manager;
    if !crate::isolated_test::in_memory_backend_allowed(&gate_for_identifier(
        &app.config().identifier,
    )) || !["kimi-code", "codex", "claude-code", "opencode"].contains(&agent_id.as_str())
        || [&tab_id, &expected_generation, &expected_session]
            .iter()
            .any(|value| value.is_empty() || value.len() > 128)
    {
        return None;
    }
    let task = tauri::async_runtime::spawn_blocking(move || {
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let catalog = kaya_core::agents::catalog::load_catalog();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let before = pty.observation_identity(&tab_id)?;
        let first = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &tab_id,
            &catalog,
            deadline,
        )
        .ok()?;
        let last = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &tab_id,
            &catalog,
            deadline,
        )
        .ok()?;
        let after = pty.observation_identity(&tab_id)?;
        if !composer_binding_stable(
            &agent_id,
            &expected_generation,
            &expected_session,
            Some((
                &first.agent_id,
                &first.generation,
                &before.session_id,
                &before.writer_registration,
            )),
            Some((
                &last.agent_id,
                &last.generation,
                &after.session_id,
                &after.writer_registration,
            )),
        ) || before != after
        {
            return None;
        }
        Some(before.writer_registration)
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .ok()?
        .ok()?
}

/// 仅隔离验收:返回固定失败类别,不返回正文、身份值、指纹或光标坐标。
#[tauri::command]
pub(crate) async fn verify_composer_diagnostic<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
) -> &'static str {
    composer_diagnostic_transaction(
        app,
        tab_id,
        agent_id,
        expected_generation,
        expected_session,
        false,
    )
    .await
}

/// 只读闭集线索；不能作为输入许可。
#[tauri::command]
pub(crate) async fn verify_opencode_composer_geometry<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
) -> &'static str {
    if agent_id != "opencode" {
        return "gate_rejected";
    }
    composer_diagnostic_transaction(
        app,
        tab_id,
        agent_id,
        expected_generation,
        expected_session,
        true,
    )
    .await
}

async fn composer_diagnostic_transaction<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
    geometry: bool,
) -> &'static str {
    use tauri::Manager;
    if !crate::isolated_test::in_memory_backend_allowed(&gate_for_identifier(
        &app.config().identifier,
    )) || !["kimi-code", "codex", "claude-code", "opencode"].contains(&agent_id.as_str())
        || [&tab_id, &expected_generation, &expected_session]
            .iter()
            .any(|value| value.is_empty() || value.len() > 128)
    {
        return "gate_rejected";
    }
    let task = tauri::async_runtime::spawn_blocking(move || {
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let catalog = kaya_core::agents::catalog::load_catalog();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let Some(before_pty) = pty.observation_identity(&tab_id) else {
            return "pty_before_unavailable";
        };
        let Ok(before_instance) = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &tab_id,
            &catalog,
            deadline,
        ) else {
            return "instance_before_unavailable";
        };
        let Some(entry) =
            kaya_core::pty::history::get_history_entry(&pty.terminal_history, &tab_id)
        else {
            return "history_unavailable";
        };
        let Some(grid) = entry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .live_grid_handle()
        else {
            return "grid_unavailable";
        };
        let frame = grid.lock().observation_frame(std::time::Instant::now());
        let watcher = kaya_core::pty::interaction_watch::InteractionWatcher::new(&catalog).0;
        let reason = composer_frame_diagnostic(&watcher, &agent_id, &frame);
        let frame_reason = if geometry {
            if reason == "input_nonempty"
                && watcher.active_dialog(&agent_id, &frame).is_none()
                && !watcher.waiting_region_unknown(&agent_id, &frame)
                && !watcher.busy_region_unknown(&agent_id, &frame)
            {
                watcher
                    .regions(&agent_id, &frame)
                    .input
                    .map_or("geometry_unknown", |input| {
                        opencode_geometry_classify(
                            &frame.text,
                            usize::from(frame.cursor.row),
                            usize::from(frame.cursor.col),
                            usize::from(input.start_row),
                        )
                    })
            } else {
                "geometry_unknown"
            }
        } else {
            reason
        };
        let Ok(after_instance) = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &tab_id,
            &catalog,
            deadline,
        ) else {
            return "instance_after_unavailable";
        };
        let Some(after_pty) = pty.observation_identity(&tab_id) else {
            return "pty_after_unavailable";
        };
        let Some(after_entry) =
            kaya_core::pty::history::get_history_entry(&pty.terminal_history, &tab_id)
        else {
            return "history_unavailable";
        };
        if !std::sync::Arc::ptr_eq(&entry, &after_entry) {
            return "history_changed";
        }
        if geometry {
            let Some(after_grid) = after_entry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .live_grid_handle()
            else {
                return "grid_unavailable";
            };
            if !std::sync::Arc::ptr_eq(&grid, &after_grid) {
                return "history_changed";
            }
        }
        if !composer_binding_stable(
            &agent_id,
            &expected_generation,
            &expected_session,
            Some((
                &before_instance.agent_id,
                &before_instance.generation,
                &before_pty.session_id,
                &before_pty.writer_registration,
            )),
            Some((
                &after_instance.agent_id,
                &after_instance.generation,
                &after_pty.session_id,
                &after_pty.writer_registration,
            )),
        ) {
            return "binding_changed";
        }
        frame_reason
    });
    match tokio::time::timeout(std::time::Duration::from_secs(5), task).await {
        Ok(Ok(reason)) => reason,
        _ => "probe_unavailable",
    }
}

// 纯形状分类，可能与真实用户草稿完全相同，不表达编辑器语义。
fn opencode_geometry_classify(text: &str, row: usize, col: usize, anchor: usize) -> &'static str {
    let lines: Vec<_> = text.lines().collect();
    let unknown = "geometry_unknown";
    if anchor >= lines.len() || row >= anchor || anchor - row > 3 {
        return unknown;
    }
    let border = |line: &str| line.trim_start().starts_with("╹▀");
    if !border(lines[anchor]) || lines.iter().filter(|line| border(line)).count() != 1 {
        return unknown;
    }
    let Some((indent, rest)) = lines[row].split_once('┃') else {
        return unknown;
    };
    if !indent.chars().all(|ch| ch == ' ') {
        return unknown;
    }
    let Some(body) = rest.strip_prefix("  ") else {
        return unknown;
    };
    let start = indent.len() + 3;
    let content = body.trim_end();
    if content.is_empty() || col < start {
        return unknown;
    }
    // Avoid interpreting variable-width Unicode cursor positions as byte offsets.
    let examples = [
        "Ask anything… \"Fix a TODO in the codebase\"",
        "Ask anything… \"What is the tech stack of this project?\"",
        "Ask anything… \"Fix broken tests\"",
    ];
    let candidate = examples.contains(&content);
    if candidate && col != start {
        return unknown;
    }
    if !candidate && (!content.is_ascii() || col > start + content.len()) {
        return unknown;
    }
    let mut status_count = 0;
    for line in &lines[row + 1..anchor] {
        let Some((prefix, after)) = line.split_once('┃') else {
            return unknown;
        };
        if prefix != indent {
            return unknown;
        }
        let content = after.trim();
        if content.is_empty() {
            continue;
        }
        if (content.starts_with("Build ·") || content.starts_with("Plan ·")) && status_count == 0
        {
            status_count += 1;
        } else {
            return unknown;
        }
    }
    if status_count != 1 {
        return unknown;
    }
    if candidate {
        "placeholder_shape"
    } else {
        "other_visible_text"
    }
}

fn composer_frame_diagnostic(
    watcher: &kaya_core::pty::interaction_watch::InteractionWatcher,
    agent: &str,
    frame: &kaya_core::pty::screen_frame::ScreenFrame,
) -> &'static str {
    use kaya_core::pty::interaction_watch::InputState;
    if !watcher.is_idle(agent, frame) {
        return "idle_mismatch";
    }
    match watcher.input_state(agent, frame) {
        InputState::Unknown => {
            let Some(input) = watcher.regions(agent, frame).input else {
                return "input_anchor_missing";
            };
            if frame.cursor.row > input.start_row {
                return "input_cursor_after_anchor";
            }
            return "input_unknown";
        }
        InputState::NonEmpty => return "input_nonempty",
        InputState::Empty => {}
    }
    if watcher.active_dialog(agent, frame).is_some() {
        return "dialog_present";
    }
    if watcher.waiting_region_unknown(agent, frame) {
        return "waiting_unknown";
    }
    if watcher.busy_region_unknown(agent, frame) {
        return "busy_unknown";
    }
    "ready"
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct VerifiedScreenSample {
    activity: kaya_core::agents::observation::screen::ScreenActivity,
    age_ms: u64,
    epoch: String,
    revision: String,
    #[serde(skip)]
    input_state: kaya_core::agents::observation::screen::InputState,
}

fn screen_sample_from_snapshot(
    entry: &kaya_core::agents::state_registry::AgentInstanceState,
    feed_captured_at: std::time::Instant,
    feed_activity: kaya_core::agents::observation::screen::ScreenActivity,
    feed_epoch: &str,
    feed_revision: u64,
    agent: &str,
    generation: &str,
    writer: &str,
    now: std::time::Instant,
) -> Option<VerifiedScreenSample> {
    use kaya_core::agents::state_registry::AgentRunState;
    if entry.state == AgentRunState::Exited
        || entry.agent_id != agent
        || generation.is_empty()
        || entry.observed_instance_generation.as_deref() != Some(generation)
        || writer.is_empty()
        || entry.screen_writer_epoch.as_deref() != Some(writer)
    {
        return None;
    }
    let observation = entry.screen_observation.as_ref()?;
    if observation.frame_fingerprint.is_empty()
        || observation.captured_at != feed_captured_at
        || observation.activity != feed_activity
        || feed_epoch.is_empty()
    {
        return None;
    }
    let age = now.checked_duration_since(observation.captured_at)?;
    let millis = age
        .as_nanos()
        .checked_add(999_999)?
        .checked_div(1_000_000)?;
    let age_ms = u64::try_from(millis).ok()?;
    if age_ms > kaya_core::agents::state_projection::SCREEN_OBSERVATION_STALE_AFTER_MS {
        return None;
    }
    Some(VerifiedScreenSample {
        activity: observation.activity,
        age_ms,
        epoch: feed_epoch.to_owned(),
        revision: feed_revision.to_string(),
        input_state: observation.input_state,
    })
}

fn screen_snapshot_stable(
    before: &kaya_core::agents::state_registry::AgentInstanceState,
    after: &kaya_core::agents::state_registry::AgentInstanceState,
) -> bool {
    before.agent_id == after.agent_id
        && before.state == after.state
        && before.observed_instance_generation == after.observed_instance_generation
        && before.screen_writer_epoch == after.screen_writer_epoch
        && before.last_observation_at == after.last_observation_at
        && before.screen_observation == after.screen_observation
}

/// 仅隔离验收：精确身份的同一屏幕采样和保守向上取整的年龄。
/// 仅回闭集活动与年龄，不回正文、指纹、进程或写域身份。
#[tauri::command]
pub(crate) async fn verify_screen_sample_age<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
) -> Option<VerifiedScreenSample> {
    use tauri::Manager;
    if !crate::isolated_test::in_memory_backend_allowed(&gate_for_identifier(
        &app.config().identifier,
    )) || !["kimi-code", "codex", "claude-code", "opencode"].contains(&agent_id.as_str())
        || [&tab_id, &expected_generation, &expected_session]
            .iter()
            .any(|v| v.is_empty() || v.len() > 128)
    {
        return None;
    }
    let task = tauri::async_runtime::spawn_blocking(move || {
        use kaya_core::agents::state_registry::{self, AgentStateRegistry};
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let registry = app.state::<AgentStateRegistry>();
        let catalog = kaya_core::agents::catalog::load_catalog();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let before_pty = pty.observation_identity(&tab_id)?;
        let before_instance = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &tab_id,
            &catalog,
            deadline,
        )
        .ok()?;
        let observation_state =
            app.state::<std::sync::Arc<crate::agent_observation_commands::AgentObservationState>>();
        let frame = observation_state.observation_feed().snapshot();
        if frame.gap || !frame.value.initialized {
            return None;
        }
        let mut matching = frame
            .value
            .instances
            .iter()
            .filter(|row| row.pane_id == tab_id && row.agent_id == agent_id);
        let row = matching.next()?;
        if matching.next().is_some() {
            return None;
        }
        let anchor = row.anchor.as_ref()?;
        if row.generation.as_deref() != Some(expected_generation.as_str())
            || anchor.pane_id != tab_id
            || anchor.agent_id != agent_id
            || anchor.generation != expected_generation
            || anchor.pty != before_pty
        {
            return None;
        }
        let feed_captured_at = row.screen_captured_at?;
        let feed_activity = row.projection.as_ref()?.activity.screen_activity;
        let feed_input = row.screen_input_state?;
        let before = state_registry::entry_snapshot(&registry, &tab_id)?;
        if before.screen_observation.as_ref()?.input_state != feed_input {
            return None;
        }
        let after_instance = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &tab_id,
            &catalog,
            deadline,
        )
        .ok()?;
        let after_pty = pty.observation_identity(&tab_id)?;
        let after = state_registry::entry_snapshot(&registry, &tab_id)?;
        if !composer_binding_stable(
            &agent_id,
            &expected_generation,
            &expected_session,
            Some((
                &before_instance.agent_id,
                &before_instance.generation,
                &before_pty.session_id,
                &before_pty.writer_registration,
            )),
            Some((
                &after_instance.agent_id,
                &after_instance.generation,
                &after_pty.session_id,
                &after_pty.writer_registration,
            )),
        ) || !screen_snapshot_stable(&before, &after)
        {
            return None;
        }
        screen_sample_from_snapshot(
            &before,
            feed_captured_at,
            feed_activity,
            &frame.epoch,
            frame.revision,
            &agent_id,
            &expected_generation,
            &before_pty.writer_registration,
            std::time::Instant::now(),
        )
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .ok()?
        .ok()?
}

#[derive(serde::Serialize)]
pub(crate) struct VerifiedInputSample {
    input_state: &'static str,
    age_ms: u64,
    epoch: String,
    revision: String,
}

impl From<VerifiedScreenSample> for VerifiedInputSample {
    fn from(sample: VerifiedScreenSample) -> Self {
        use kaya_core::agents::observation::screen::InputState;
        Self {
            input_state: match sample.input_state {
                InputState::Empty => "empty",
                InputState::NonEmpty => "non_empty",
                InputState::Unknown => "unknown",
            },
            age_ms: sample.age_ms,
            epoch: sample.epoch,
            revision: sample.revision,
        }
    }
}

/// 仅隔离验收：与不可变 feed 行同源的输入状态，不扩生产 wire。
#[tauri::command]
pub(crate) async fn verify_screen_input_sample_age<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
) -> Option<VerifiedInputSample> {
    verify_screen_sample_age(app, tab_id, agent_id, expected_generation, expected_session)
        .await
        .map(Into::into)
}

fn valid_synthetic_marker(marker: &str) -> bool {
    marker.len() == 35
        && marker.starts_with("g2-")
        && marker.as_bytes()[3..]
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

/// 实际光标紧接唯一完整 marker，且输入行具有该 CLI 已观察的邻近结构。
/// OpenCode 尚无独立确证的输入框几何，保守返回 false。
fn synthetic_marker_on_composer(
    agent: &str,
    frame: &kaya_core::pty::screen_frame::ScreenFrame,
    marker: &str,
) -> bool {
    if !valid_synthetic_marker(marker) || frame.text.matches(marker).count() != 1 {
        return false;
    }
    let lines: Vec<_> = frame.text.lines().collect();
    let row = usize::from(frame.cursor.row);
    let Some(line) = lines.get(row) else {
        return false;
    };
    let Some((prefix, suffix)) = line.split_once(marker) else {
        return false;
    };
    if usize::from(frame.cursor.col) != prefix.chars().count() + marker.len() {
        return false;
    }
    let upper = row
        .checked_sub(1)
        .and_then(|r| lines.get(r))
        .copied()
        .unwrap_or("")
        .trim();
    let lower = lines.get(row + 1).copied().unwrap_or("").trim();
    let divider = |line: &str| line.chars().count() >= 3 && line.chars().all(|c| c == '─');
    match agent {
        "kimi-code" => {
            let Some(body) = prefix.trim_start_matches(' ').strip_prefix('│') else {
                return false;
            };
            upper.starts_with('╭')
                && lower.starts_with('╰')
                && body.trim() == ">"
                && body.chars().all(|c| c == ' ' || c == '>')
                && suffix.trim() == "│"
        }
        "claude-code" => {
            prefix.trim() == "❯" && suffix.trim().is_empty() && divider(upper) && divider(lower)
        }
        "codex" => {
            let status = lines
                .iter()
                .skip(row + 1)
                .take(3)
                .find(|line| !line.trim().is_empty());
            prefix.trim() == "›"
                && suffix.trim().is_empty()
                && status.is_some_and(|line| line.contains(" · "))
        }
        // 尚无独立可确认的 OpenCode 空框几何。
        _ => false,
    }
}

/// 独立于输入状态 parser 的 marker 真值；只回布尔且绑定原实例和 PTY。
#[tauri::command]
pub(crate) async fn verify_synthetic_marker<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
    marker: String,
) -> bool {
    use tauri::Manager;
    if !crate::isolated_test::in_memory_backend_allowed(&gate_for_identifier(
        &app.config().identifier,
    )) || !["kimi-code", "codex", "claude-code"].contains(&agent_id.as_str())
        || !valid_synthetic_marker(&marker)
        || [&tab_id, &expected_generation, &expected_session]
            .iter()
            .any(|v| v.is_empty() || v.len() > 128)
    {
        return false;
    }
    let task = tauri::async_runtime::spawn_blocking(move || {
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let catalog = kaya_core::agents::catalog::load_catalog();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let before_pty = pty.observation_identity(&tab_id)?;
        let before_instance = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &tab_id,
            &catalog,
            deadline,
        )
        .ok()?;
        let entry = kaya_core::pty::history::get_history_entry(&pty.terminal_history, &tab_id)?;
        let grid = entry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .live_grid_handle()?;
        let frame = grid.lock().observation_frame(std::time::Instant::now());
        let watcher = kaya_core::pty::interaction_watch::InteractionWatcher::new(&catalog).0;
        let matched = synthetic_marker_on_composer(&agent_id, &frame, &marker)
            && watcher.active_dialog(&agent_id, &frame).is_none()
            && !watcher.waiting_region_unknown(&agent_id, &frame)
            && !watcher.busy_region_unknown(&agent_id, &frame);
        let after_instance = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &tab_id,
            &catalog,
            deadline,
        )
        .ok()?;
        let after_pty = pty.observation_identity(&tab_id)?;
        let after_entry =
            kaya_core::pty::history::get_history_entry(&pty.terminal_history, &tab_id)?;
        Some(
            matched
                && std::sync::Arc::ptr_eq(&entry, &after_entry)
                && composer_binding_stable(
                    &agent_id,
                    &expected_generation,
                    &expected_session,
                    Some((
                        &before_instance.agent_id,
                        &before_instance.generation,
                        &before_pty.session_id,
                        &before_pty.writer_registration,
                    )),
                    Some((
                        &after_instance.agent_id,
                        &after_instance.generation,
                        &after_pty.session_id,
                        &after_pty.writer_registration,
                    )),
                ),
        )
    });
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(5), task).await,
        Ok(Ok(Some(true)))
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DraftCheckpointReason {
    Ready,
    Forbidden,
    PtyBeforeUnavailable,
    ProcessBeforeUnavailable,
    FeedGapOrUninitialized,
    FeedRowMissingOrAmbiguous,
    FeedAnchorMismatch,
    FeedCaptureMissing,
    FeedProjectionMissing,
    ProjectionConflict,
    RegistryBeforeUnavailable,
    ScreenObservationMissing,
    InputStateMismatch,
    HistoryUnavailable,
    GridUnavailable,
    WatcherCaptureMissing,
    CaptureStampMismatch,
    ResizeMismatch,
    RenderFingerprintMismatch,
    LiveSnapshotMismatch,
    PhysicalRowsMismatch,
    MarkerGeometryMismatch,
    DialogUncertain,
    ProcessAfterUnavailable,
    PtyAfterUnavailable,
    RegistryAfterUnavailable,
    HistoryAfterUnavailable,
    GridAfterUnavailable,
    BindingOrRegistryChanged,
    ScreenSampleRejected,
    SourceBusyOrChanged,
    SourceGap,
    SourceWatermarkChanged,
    SourcePendingEdge,
    ProbeUnavailable,
}

use crate::agent_observation_commands::feed::ScreenCaptureStamp;

/// 返回同一内部检查的闭集首个失败原因；绝不返回任何画面或哈希。
fn physical_draft_rejection(
    entry: &kaya_core::agents::state_registry::AgentInstanceState,
    stamp: Option<&ScreenCaptureStamp>,
    live: &kaya_core::pty::screen_frame::ScreenFrame,
    raw: &kaya_core::pty::screen::ScreenSnapshot,
    captured_at: std::time::Instant,
) -> Option<DraftCheckpointReason> {
    use DraftCheckpointReason as R;
    let Some(source) = entry.screen_observation.as_ref() else {
        return Some(R::ScreenObservationMissing);
    };
    let Some(stamp) = stamp else {
        return Some(R::WatcherCaptureMissing);
    };
    if source.captured_at != captured_at
        || !stamp.matches(
            &entry.agent_id,
            entry
                .observed_instance_generation
                .as_deref()
                .unwrap_or_default(),
            entry.screen_writer_epoch.as_deref().unwrap_or_default(),
            source,
        )
    {
        return Some(R::CaptureStampMismatch);
    }
    if source.resize_generation != live.resize_generation {
        return Some(R::ResizeMismatch);
    }
    if source.frame_fingerprint != live.frame_fingerprint {
        return Some(R::RenderFingerprintMismatch);
    }
    if raw.text != live.text
        || raw.cursor_row != live.cursor.row
        || raw.cursor_col != live.cursor.col
        || raw.rows != live.rows
        || raw.cols != live.cols
    {
        return Some(R::LiveSnapshotMismatch);
    }
    if raw.observation_fingerprint(live.resize_generation) != stamp.physical_fingerprint {
        return Some(R::PhysicalRowsMismatch);
    }
    None
}

#[cfg(test)]
fn physical_draft_frame_matches(
    entry: &kaya_core::agents::state_registry::AgentInstanceState,
    stamp: Option<&ScreenCaptureStamp>,
    live: &kaya_core::pty::screen_frame::ScreenFrame,
    raw: &kaya_core::pty::screen::ScreenSnapshot,
    captured_at: std::time::Instant,
) -> bool {
    physical_draft_rejection(entry, stamp, live, raw, captured_at).is_none()
}

#[derive(serde::Serialize)]
pub(crate) struct VerifiedDraftCheckpoint {
    epoch: String,
    revision: String,
    age_ms: u64,
    input_state: &'static str,
    activity: kaya_core::agents::observation::screen::ScreenActivity,
    marker: bool,
}

#[derive(serde::Serialize)]
pub(crate) struct DraftCheckpointDiagnostic {
    reason: DraftCheckpointReason,
    checkpoint: Option<VerifiedDraftCheckpoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    layout: Option<&'static str>,
}

/// 旧接口保留原 null/DTO 形态；诊断与旧接口使用同一个检查实现。
#[tauri::command]
pub(crate) async fn verify_draft_checkpoint<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
    marker: String,
) -> Option<VerifiedDraftCheckpoint> {
    draft_checkpoint_outcome(
        app,
        tab_id,
        agent_id,
        expected_generation,
        expected_session,
        marker,
    )
    .await
    .ok()
    .map(|(checkpoint, _)| checkpoint)
}

/// 同一次采样返回闭集原因；成功附原 checkpoint，拒绝附 null。
#[tauri::command]
pub(crate) async fn verify_draft_checkpoint_diagnostic<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
    marker: String,
) -> DraftCheckpointDiagnostic {
    match draft_checkpoint_outcome(
        app,
        tab_id,
        agent_id,
        expected_generation,
        expected_session,
        marker,
    )
    .await
    {
        Ok((checkpoint, layout)) => DraftCheckpointDiagnostic {
            reason: DraftCheckpointReason::Ready,
            checkpoint: Some(checkpoint),
            layout: Some(layout),
        },
        Err(reason) => DraftCheckpointDiagnostic {
            reason,
            checkpoint: None,
            layout: None,
        },
    }
}

async fn draft_checkpoint_outcome<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
    marker: String,
) -> Result<(VerifiedDraftCheckpoint, &'static str), DraftCheckpointReason> {
    use tauri::Manager;
    use DraftCheckpointReason as R;
    if !crate::isolated_test::in_memory_backend_allowed(&gate_for_identifier(
        &app.config().identifier,
    )) || !["kimi-code", "codex", "claude-code"].contains(&agent_id.as_str())
        || !valid_synthetic_marker(&marker)
        || [&tab_id, &expected_generation, &expected_session]
            .iter()
            .any(|v| v.is_empty() || v.len() > 128)
    {
        return Err(R::Forbidden);
    }
    let task = tauri::async_runtime::spawn_blocking(move || {
        use kaya_core::agents::state_registry::{self, AgentStateRegistry};
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let registry = app.state::<AgentStateRegistry>();
        let state =
            app.state::<std::sync::Arc<crate::agent_observation_commands::AgentObservationState>>();
        let feed = state.observation_feed();
        let catalog = kaya_core::agents::catalog::load_catalog();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        feed.with_current_source(
            || -> Result<(VerifiedDraftCheckpoint, &'static str), R> {
                let first_pty = pty
                    .observation_identity(&tab_id)
                    .ok_or(R::PtyBeforeUnavailable)?;
                let first_instance = crate::agent_runtime_config_tauri::sample_instance_info(
                    &pty.terminal_writers,
                    &tab_id,
                    &catalog,
                    deadline,
                )
                .map_err(|_| R::ProcessBeforeUnavailable)?;
                let frame = feed.snapshot();
                if frame.gap || !frame.value.initialized {
                    return Err(R::FeedGapOrUninitialized);
                }
                let mut rows = frame
                    .value
                    .instances
                    .iter()
                    .filter(|row| row.pane_id == tab_id && row.agent_id == agent_id);
                let row = rows.next().ok_or(R::FeedRowMissingOrAmbiguous)?;
                if rows.next().is_some() {
                    return Err(R::FeedRowMissingOrAmbiguous);
                }
                let anchor = row.anchor.as_ref().ok_or(R::FeedAnchorMismatch)?;
                if row.generation.as_deref() != Some(expected_generation.as_str())
                    || anchor.pane_id != tab_id
                    || anchor.agent_id != agent_id
                    || anchor.generation != expected_generation
                    || anchor.pty != first_pty
                {
                    return Err(R::FeedAnchorMismatch);
                }
                let captured_at = row.screen_captured_at.ok_or(R::FeedCaptureMissing)?;
                let input = row.screen_input_state.ok_or(R::FeedCaptureMissing)?;
                let projection = row.projection.as_ref().ok_or(R::FeedProjectionMissing)?;
                if projection.activity.conflict {
                    return Err(R::ProjectionConflict);
                }
                let activity = projection.activity.screen_activity;
                let before = state_registry::entry_snapshot(&registry, &tab_id)
                    .ok_or(R::RegistryBeforeUnavailable)?;
                if before
                    .screen_observation
                    .as_ref()
                    .ok_or(R::ScreenObservationMissing)?
                    .input_state
                    != input
                {
                    return Err(R::InputStateMismatch);
                }
                let entry =
                    kaya_core::pty::history::get_history_entry(&pty.terminal_history, &tab_id)
                        .ok_or(R::HistoryUnavailable)?;
                let grid = entry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .live_grid_handle()
                    .ok_or(R::GridUnavailable)?;
                let (live, raw) = {
                    let mut guard = grid.lock();
                    let live = guard.observation_frame(std::time::Instant::now());
                    let raw = guard.input_snapshot();
                    (live, raw)
                };
                if let Some(reason) = physical_draft_rejection(
                    &before,
                    row.screen_capture_stamp.as_ref(),
                    &live,
                    &raw,
                    captured_at,
                ) {
                    return Err(reason);
                }
                if !synthetic_marker_on_composer(&agent_id, &live, &marker) {
                    return Err(R::MarkerGeometryMismatch);
                }
                let watcher =
                    kaya_core::pty::interaction_watch::InteractionWatcher::new(&catalog).0;
                if watcher.active_dialog(&agent_id, &live).is_some()
                    || watcher.waiting_region_unknown(&agent_id, &live)
                    || watcher.busy_region_unknown(&agent_id, &live)
                {
                    return Err(R::DialogUncertain);
                }
                let last_instance = crate::agent_runtime_config_tauri::sample_instance_info(
                    &pty.terminal_writers,
                    &tab_id,
                    &catalog,
                    deadline,
                )
                .map_err(|_| R::ProcessAfterUnavailable)?;
                let last_pty = pty
                    .observation_identity(&tab_id)
                    .ok_or(R::PtyAfterUnavailable)?;
                let after = state_registry::entry_snapshot(&registry, &tab_id)
                    .ok_or(R::RegistryAfterUnavailable)?;
                let last_entry =
                    kaya_core::pty::history::get_history_entry(&pty.terminal_history, &tab_id)
                        .ok_or(R::HistoryAfterUnavailable)?;
                let last_grid = last_entry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .live_grid_handle()
                    .ok_or(R::GridAfterUnavailable)?;
                if !std::sync::Arc::ptr_eq(&entry, &last_entry)
                    || !std::sync::Arc::ptr_eq(&grid, &last_grid)
                    || !screen_snapshot_stable(&before, &after)
                    || !composer_binding_stable(
                        &agent_id,
                        &expected_generation,
                        &expected_session,
                        Some((
                            &first_instance.agent_id,
                            &first_instance.generation,
                            &first_pty.session_id,
                            &first_pty.writer_registration,
                        )),
                        Some((
                            &last_instance.agent_id,
                            &last_instance.generation,
                            &last_pty.session_id,
                            &last_pty.writer_registration,
                        )),
                    )
                {
                    return Err(R::BindingOrRegistryChanged);
                }
                let sample = screen_sample_from_snapshot(
                    &before,
                    captured_at,
                    activity,
                    &frame.epoch,
                    frame.revision,
                    &agent_id,
                    &expected_generation,
                    &first_pty.writer_registration,
                    std::time::Instant::now(),
                )
                .ok_or(R::ScreenSampleRejected)?;
                let input_state = match input {
                    kaya_core::agents::observation::screen::InputState::Empty => "empty",
                    kaya_core::agents::observation::screen::InputState::NonEmpty => "non_empty",
                    kaya_core::agents::observation::screen::InputState::Unknown => "unknown",
                };
                let layout = watcher.observed_single_line_draft_layout(&agent_id, &live);
                let layout = if agent_id == "codex"
                    && input_state == "unknown"
                    && layout == "codex_footer_multiple_rows"
                {
                    watcher
                        .observed_codex_multiple_footer_diagnostic(&live)
                        .unwrap_or(layout)
                } else {
                    layout
                };
                Ok((
                    VerifiedDraftCheckpoint {
                        epoch: sample.epoch,
                        revision: sample.revision,
                        age_ms: sample.age_ms,
                        input_state,
                        activity,
                        marker: true,
                    },
                    layout,
                ))
            },
            |candidate, source| {
                let (candidate, layout) = candidate?;
                if source.gap_pending || source.frame.gap {
                    return Err(R::SourceGap);
                }
                if source.frame.epoch != candidate.epoch
                    || source.frame.revision.to_string() != candidate.revision
                {
                    return Err(R::SourceWatermarkChanged);
                }
                if source
                    .pending_edges
                    .iter()
                    .any(|edge| edge.pane_id == tab_id)
                {
                    return Err(R::SourcePendingEdge);
                }
                Ok((candidate, layout))
            },
        )
        .unwrap_or(Err(R::SourceBusyOrChanged))
    });
    match tokio::time::timeout(std::time::Duration::from_secs(5), task).await {
        Ok(Ok(outcome)) => outcome,
        _ => Err(R::ProbeUnavailable),
    }
}

/// 仅同屏来源年龄；effective 状态若来自 native，不可借用此年龄。
#[derive(serde::Serialize)]
pub(crate) struct VerifiedWaitCheckpoint {
    epoch: String,
    revision: String,
    screen_age_ms: u64,
    screen_activity: kaya_core::agents::observation::screen::ScreenActivity,
    effective_activity: kaya_core::agents::state_projection::ProjectedActivity,
    effective_source: Option<kaya_core::agents::state_projection::ProjectionSource>,
    effective_health: kaya_core::agents::state_projection::EvidenceHealth,
    raw_prompt: bool,
}

/// 隔离只读：raw 提示、物理帧与同一 feed 行相符；不输出屏幕或标识。
#[tauri::command]
pub(crate) async fn verify_wait_checkpoint<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
    nonce: String,
) -> Option<VerifiedWaitCheckpoint> {
    wait_checkpoint_outcome(
        app,
        tab_id,
        agent_id,
        expected_generation,
        expected_session,
        nonce,
    )
    .await
    .ok()
}

fn wait_target_row<'a>(
    rows: &'a [crate::agent_observation_commands::feed::FeedInstance],
    pane: &str,
    agent: &str,
) -> Option<&'a crate::agent_observation_commands::feed::FeedInstance> {
    let mut hits = rows
        .iter()
        .filter(|row| row.pane_id == pane && row.agent_id == agent);
    let row = hits.next()?;
    hits.next().is_none().then_some(row)
}

fn wait_source_current(
    candidate: &VerifiedWaitCheckpoint,
    pane: &str,
    source: kaya_core::agents::observation::feed::ObservationSourceView<
        '_,
        crate::agent_observation_commands::feed::ObservationFeedValue,
        crate::agent_observation_commands::feed::ObservationEdge,
    >,
) -> bool {
    !source.gap_pending
        && !source.frame.gap
        && source.frame.epoch == candidate.epoch
        && source.frame.revision.to_string() == candidate.revision
        && !source.pending_edges.iter().any(|edge| edge.pane_id == pane)
}

async fn wait_checkpoint_outcome<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
    nonce: String,
) -> Result<VerifiedWaitCheckpoint, DraftCheckpointReason> {
    use tauri::Manager;
    use DraftCheckpointReason as R;
    if !crate::isolated_test::in_memory_backend_allowed(&gate_for_identifier(
        &app.config().identifier,
    )) || agent_id != "kimi-code"
        || !crate::verify_wait_probe::valid_nonce(&nonce)
        || [&tab_id, &expected_generation, &expected_session]
            .iter()
            .any(|v| v.is_empty() || v.len() > 128)
    {
        return Err(R::Forbidden);
    }
    let task = tauri::async_runtime::spawn_blocking(move || {
        use kaya_core::agents::state_registry::{self, AgentStateRegistry};
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let registry = app.state::<AgentStateRegistry>();
        let state =
            app.state::<std::sync::Arc<crate::agent_observation_commands::AgentObservationState>>();
        let feed = state.observation_feed();
        let catalog = kaya_core::agents::catalog::load_catalog();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        feed.with_current_source(
            || -> Result<VerifiedWaitCheckpoint, R> {
                let first_pty = pty
                    .observation_identity(&tab_id)
                    .ok_or(R::PtyBeforeUnavailable)?;
                let first_instance = crate::agent_runtime_config_tauri::sample_instance_info(
                    &pty.terminal_writers,
                    &tab_id,
                    &catalog,
                    deadline,
                )
                .map_err(|_| R::ProcessBeforeUnavailable)?;
                let frame = feed.snapshot();
                if frame.gap || !frame.value.initialized {
                    return Err(R::FeedGapOrUninitialized);
                }
                let row = wait_target_row(&frame.value.instances, &tab_id, &agent_id)
                    .ok_or(R::FeedRowMissingOrAmbiguous)?;
                let anchor = row.anchor.as_ref().ok_or(R::FeedAnchorMismatch)?;
                if row.generation.as_deref() != Some(expected_generation.as_str())
                    || anchor.pane_id != tab_id
                    || anchor.agent_id != agent_id
                    || anchor.generation != expected_generation
                    || anchor.pty != first_pty
                {
                    return Err(R::FeedAnchorMismatch);
                }
                let captured_at = row.screen_captured_at.ok_or(R::FeedCaptureMissing)?;
                let input = row.screen_input_state.ok_or(R::FeedCaptureMissing)?;
                let projection = row.projection.as_ref().ok_or(R::FeedProjectionMissing)?;
                if projection.activity.conflict {
                    return Err(R::ProjectionConflict);
                }
                let activity = projection.activity.screen_activity;
                let before = state_registry::entry_snapshot(&registry, &tab_id)
                    .ok_or(R::RegistryBeforeUnavailable)?;
                if before
                    .screen_observation
                    .as_ref()
                    .ok_or(R::ScreenObservationMissing)?
                    .input_state
                    != input
                {
                    return Err(R::InputStateMismatch);
                }
                let entry =
                    kaya_core::pty::history::get_history_entry(&pty.terminal_history, &tab_id)
                        .ok_or(R::HistoryUnavailable)?;
                let grid = entry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .live_grid_handle()
                    .ok_or(R::GridUnavailable)?;
                let (live, raw) = {
                    let mut guard = grid.lock();
                    let live = guard.observation_frame(std::time::Instant::now());
                    let raw = guard.input_snapshot();
                    (live, raw)
                };
                if let Some(reason) = physical_draft_rejection(
                    &before,
                    row.screen_capture_stamp.as_ref(),
                    &live,
                    &raw,
                    captured_at,
                ) {
                    return Err(reason);
                }
                if row
                    .screen_capture_stamp
                    .as_ref()
                    .map(|stamp| stamp.cursor_hidden)
                    != Some(live.cursor_hidden)
                    || !crate::verify_wait_probe::raw_wait_prompt_matches(
                        &agent_id, "input", &live, &nonce,
                    )
                {
                    return Err(R::MarkerGeometryMismatch);
                }
                let last_instance = crate::agent_runtime_config_tauri::sample_instance_info(
                    &pty.terminal_writers,
                    &tab_id,
                    &catalog,
                    deadline,
                )
                .map_err(|_| R::ProcessAfterUnavailable)?;
                let last_pty = pty
                    .observation_identity(&tab_id)
                    .ok_or(R::PtyAfterUnavailable)?;
                let after = state_registry::entry_snapshot(&registry, &tab_id)
                    .ok_or(R::RegistryAfterUnavailable)?;
                let last_entry =
                    kaya_core::pty::history::get_history_entry(&pty.terminal_history, &tab_id)
                        .ok_or(R::HistoryAfterUnavailable)?;
                let last_grid = last_entry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .live_grid_handle()
                    .ok_or(R::GridAfterUnavailable)?;
                if !std::sync::Arc::ptr_eq(&entry, &last_entry)
                    || !std::sync::Arc::ptr_eq(&grid, &last_grid)
                    || !screen_snapshot_stable(&before, &after)
                    || !composer_binding_stable(
                        &agent_id,
                        &expected_generation,
                        &expected_session,
                        Some((
                            &first_instance.agent_id,
                            &first_instance.generation,
                            &first_pty.session_id,
                            &first_pty.writer_registration,
                        )),
                        Some((
                            &last_instance.agent_id,
                            &last_instance.generation,
                            &last_pty.session_id,
                            &last_pty.writer_registration,
                        )),
                    )
                {
                    return Err(R::BindingOrRegistryChanged);
                }
                let sample = screen_sample_from_snapshot(
                    &before,
                    captured_at,
                    activity,
                    &frame.epoch,
                    frame.revision,
                    &agent_id,
                    &expected_generation,
                    &first_pty.writer_registration,
                    std::time::Instant::now(),
                )
                .ok_or(R::ScreenSampleRejected)?;
                Ok(VerifiedWaitCheckpoint {
                    epoch: sample.epoch,
                    revision: sample.revision,
                    screen_age_ms: sample.age_ms,
                    screen_activity: activity,
                    effective_activity: projection.activity.effective_value,
                    effective_source: projection.activity.source,
                    effective_health: projection.activity.health,
                    raw_prompt: true,
                })
            },
            |candidate, source| {
                let candidate = candidate?;
                if !wait_source_current(&candidate, &tab_id, source) {
                    return Err(R::SourceGap);
                }
                Ok(candidate)
            },
        )
        .unwrap_or(Err(R::SourceBusyOrChanged))
    });
    match tokio::time::timeout(std::time::Duration::from_secs(5), task).await {
        Ok(Ok(outcome)) => outcome,
        _ => Err(R::ProbeUnavailable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn homepage_placeholder_shape_is_only_a_candidate() {
        let frame =
            "  ┃  Ask anything… \"Fix a TODO in the codebase\"\n  ┃\n  ┃  Build · model\n  ╹▀▀▀▀▀▀";
        assert_eq!(
            opencode_geometry_classify(frame, 0, 5, 3),
            "placeholder_shape"
        );
        // An identical actual draft is indistinguishable, so the code says shape only.
        assert_ne!(opencode_geometry_classify(frame, 0, 5, 3), "empty");
    }
    #[test]
    fn a_different_visible_line_is_not_proven_editor_content() {
        let frame = "  ┃  hello\n  ┃\n  ┃  Build · model\n  ╹▀▀▀▀▀▀";
        assert_eq!(
            opencode_geometry_classify(frame, 0, 10, 3),
            "other_visible_text"
        );
    }
    #[test]
    fn refuses_ambiguous_or_wrong_cursor_geometry() {
        let frame =
            "  ┃  Ask anything… \"Fix a TODO in the codebase\"\n  ┃\n  ┃  Build · model\n  ╹▀▀▀▀▀▀";
        assert_eq!(
            opencode_geometry_classify(frame, 0, 6, 3),
            "geometry_unknown"
        );
        assert_eq!(
            opencode_geometry_classify(frame, 1, 5, 3),
            "geometry_unknown"
        );
        assert_eq!(
            opencode_geometry_classify(frame, 0, 5, 2),
            "geometry_unknown"
        );
        assert_eq!(
            opencode_geometry_classify("  ╹▀▀\n  ┃  hello\n  ╹▀▀", 1, 8, 2),
            "geometry_unknown"
        );
        assert_eq!(
            opencode_geometry_classify("  ┃  hello\n  ┃  more\n  ┃  Build · model\n  ╹▀▀", 0, 8, 3),
            "geometry_unknown"
        );
        assert_eq!(
            opencode_geometry_classify("  ┃  hello\n  ┃\n  ╹▀▀", 0, 80, 2),
            "geometry_unknown"
        );
    }

    #[test]
    fn composer_probe_requires_matching_pty_and_foreground_before_and_after() {
        let before = Some(("kimi-code", "42:100", "session-a", "writer-a"));
        assert!(composer_binding_stable(
            "kimi-code",
            "42:100",
            "session-a",
            before,
            before
        ));
        assert!(!composer_binding_stable(
            "kimi-code",
            "42:100",
            "session-a",
            before,
            Some(("kimi-code", "42:101", "session-a", "writer-a"))
        ));
        assert!(!composer_binding_stable(
            "kimi-code",
            "42:100",
            "session-a",
            before,
            Some(("kimi-code", "42:100", "session-b", "writer-a"))
        ));
        assert!(!composer_binding_stable(
            "kimi-code",
            "42:100",
            "session-a",
            before,
            Some(("kimi-code", "42:100", "session-a", "writer-b"))
        ));
        assert!(!composer_binding_stable(
            "kimi-code",
            "42:100",
            "session-a",
            before,
            None
        ));
    }

    #[test]
    fn composer_probe_rejects_drafts_and_dialogs_without_exposing_screen() {
        use kaya_core::pty::screen_frame::ScreenFrame;
        let catalog = kaya_core::agents::catalog::load_catalog_from(None);
        let watcher = kaya_core::pty::interaction_watch::InteractionWatcher::new(&catalog).0;
        let frame = |s| ScreenFrame::for_test_with_cursor(s, 0, 2, 5);
        assert!(composer_frame_ready(
            &watcher,
            "kimi-code",
            &frame(
                "…\n ╭──────────╮\n │ >        │\n ╰──────────╯\n  deepseek-v4-flash thinking\n"
            )
        ));
        assert!(!composer_frame_ready(
            &watcher,
            "kimi-code",
            &frame(
                "…\n ╭──────────╮\n │ > draft  │\n ╰──────────╯\n  deepseek-v4-flash thinking\n"
            )
        ));
        assert!(!composer_frame_ready(
            &watcher,
            "kimi-code",
            &frame("…\n ▶ Run this command?\n ▶ 1. Approve once\n   2. Reject\n")
        ));
    }

    #[test]
    fn composer_diagnostic_exposes_only_closed_reasons_and_agrees_with_ready() {
        use kaya_core::pty::screen_frame::ScreenFrame;
        let catalog = kaya_core::agents::catalog::load_catalog_from(None);
        let watcher = kaya_core::pty::interaction_watch::InteractionWatcher::new(&catalog).0;
        let frame = |s| ScreenFrame::for_test_with_cursor(s, 0, 2, 5);
        let empty =
            frame("…\n ╭──────────╮\n │ >        │\n ╰──────────╯\n  deepseek-v4-flash thinking\n");
        let draft =
            frame("…\n ╭──────────╮\n │ > draft  │\n ╰──────────╯\n  deepseek-v4-flash thinking\n");
        let unknown = ScreenFrame::for_test_with_cursor("  ┃  prior or draft\n  ┃\n  ┃  Build · DeepSeek V4 Flash\n  ╹▀▀▀▀▀▀▀▀\n  ctrl+p commands", 0, 1, 4);
        assert_eq!(
            composer_frame_diagnostic(&watcher, "kimi-code", &empty),
            "ready"
        );
        assert_eq!(
            composer_frame_diagnostic(&watcher, "kimi-code", &draft),
            "idle_mismatch"
        );
        assert_eq!(
            composer_frame_diagnostic(&watcher, "opencode", &unknown),
            "input_unknown"
        );
        for (agent, frame) in [
            ("kimi-code", empty),
            ("kimi-code", draft),
            ("opencode", unknown),
        ] {
            assert_eq!(
                composer_frame_diagnostic(&watcher, agent, &frame) == "ready",
                composer_frame_ready(&watcher, agent, &frame)
            );
        }
    }

    #[test]
    fn screen_sample_requires_same_live_anchored_snapshot_and_ceil_age() {
        use kaya_core::agents::{
            observation::screen::{InputState, ScreenActivity, ScreenObservation},
            state_registry::{self, AgentRunState, ScreenObservationUpdate},
        };
        use std::time::{Duration, Instant};
        let registry = state_registry::new_agent_state_registry();
        state_registry::seed(
            &registry,
            "pane",
            "codex",
            AgentRunState::Busy,
            String::new(),
            vec![],
            None,
        );
        state_registry::reconcile_observed_instance(&registry, "pane", "codex", Some("42:1"));
        let now = Instant::now();
        let observation = ScreenObservation {
            activity: ScreenActivity::Active,
            input_state: InputState::Unknown,
            captured_at: now - Duration::from_micros(1_001),
            frame_fingerprint: "private".into(),
            resize_generation: 3,
        };
        state_registry::replace_screen_observations(
            &registry,
            [(
                "pane".into(),
                ScreenObservationUpdate {
                    agent_id: "codex".into(),
                    instance_generation: Some("42:1".into()),
                    writer_epoch: Some("writer".into()),
                    observation,
                },
            )]
            .into(),
        );
        let entry = state_registry::entry_snapshot(&registry, "pane").unwrap();
        let captured_at = entry.screen_observation.as_ref().unwrap().captured_at;
        let sample = |entry: &_, captured, activity, epoch: &str, revision| {
            screen_sample_from_snapshot(
                entry, captured, activity, epoch, revision, "codex", "42:1", "writer", now,
            )
        };
        let value = sample(&entry, captured_at, ScreenActivity::Active, "epoch", 7).unwrap();
        assert_eq!(
            serde_json::to_value(&value).unwrap(),
            serde_json::json!({"activity":"active", "age_ms":2, "epoch":"epoch", "revision":"7"})
        );
        assert!(sample(
            &entry,
            captured_at - Duration::from_millis(1),
            ScreenActivity::Active,
            "epoch",
            7
        )
        .is_none());
        assert!(sample(&entry, captured_at, ScreenActivity::Waiting, "epoch", 7).is_none());
        assert!(sample(&entry, captured_at, ScreenActivity::Active, "", 7).is_none());
        let mut changed = entry.clone();
        changed.last_observation_at += Duration::from_millis(1);
        assert!(!screen_snapshot_stable(&entry, &changed));
        assert!(screen_snapshot_stable(&entry, &entry));
        changed = entry.clone();
        changed.screen_writer_epoch = Some("wrong".into());
        assert!(sample(&changed, captured_at, ScreenActivity::Active, "epoch", 7).is_none());
        changed = entry.clone();
        changed.observed_instance_generation = Some("42:2".into());
        assert!(sample(&changed, captured_at, ScreenActivity::Active, "epoch", 7).is_none());
        changed = entry.clone();
        changed.state = AgentRunState::Exited;
        assert!(sample(&changed, captured_at, ScreenActivity::Active, "epoch", 7).is_none());
        changed = entry.clone();
        changed.screen_observation = None;
        assert!(sample(&changed, captured_at, ScreenActivity::Active, "epoch", 7).is_none());
        assert!(screen_sample_from_snapshot(
            &entry,
            captured_at,
            ScreenActivity::Active,
            "epoch",
            7,
            "codex",
            "42:1",
            "writer",
            now - Duration::from_secs(1)
        )
        .is_none());
        assert!(screen_sample_from_snapshot(
            &entry,
            captured_at,
            ScreenActivity::Active,
            "epoch",
            7,
            "codex",
            "42:1",
            "writer",
            now + Duration::from_secs(31)
        )
        .is_none());
    }

    #[test]
    fn synthetic_marker_requires_unique_whole_input_row_and_real_cursor() {
        use kaya_core::pty::screen_frame::ScreenFrame;
        let marker = "g2-0123456789abcdef0123456789abcdef";
        let make = |row: &str, cursor_col: u16| {
            ScreenFrame::for_test_with_cursor(&format!("header\n ╭──────────────────────────────────────────╮\n{row}\n ╰──────────────────────────────────────────╯\n footer"), 0, 2, cursor_col)
        };
        let good = make(&format!(" │ > {marker} │"), 5 + marker.len() as u16);
        assert!(synthetic_marker_on_composer("kimi-code", &good, marker));
        assert!(!synthetic_marker_on_composer(
            "kimi-code",
            &good,
            "not-a-marker"
        ));
        assert!(!synthetic_marker_on_composer("codex", &good, marker));
        assert!(!synthetic_marker_on_composer(
            "kimi-code",
            &make(&format!(" │ > {marker} │"), 1),
            marker
        ));
        assert!(!synthetic_marker_on_composer(
            "kimi-code",
            &make(&format!(" │ > x{marker} │"), 6 + marker.len() as u16),
            marker
        ));
        assert!(!synthetic_marker_on_composer(
            "kimi-code",
            &make(&format!(" │ > {marker}x │"), 5 + marker.len() as u16),
            marker
        ));
        let duplicate = ScreenFrame::for_test_with_cursor(
            &format!("{marker}\n ╭─────────╮\n │ > {marker} │\n ╰─────────╯"),
            0,
            2,
            5 + marker.len() as u16,
        );
        assert!(!synthetic_marker_on_composer(
            "kimi-code",
            &duplicate,
            marker
        ));
        let without_border = ScreenFrame::for_test_with_cursor(
            &format!("header\n │ > {marker} │\n other"),
            0,
            1,
            5 + marker.len() as u16,
        );
        assert!(!synthetic_marker_on_composer(
            "kimi-code",
            &without_border,
            marker
        ));
        let claude = ScreenFrame::for_test_with_cursor(
            &format!("──────────\n❯ {marker}\n──────────\n  ⏵⏵ auto mode"),
            0,
            1,
            2 + marker.len() as u16,
        );
        let codex = ScreenFrame::for_test_with_cursor(
            &format!("history\n› {marker}\n\n  model · project"),
            0,
            1,
            2 + marker.len() as u16,
        );
        assert!(synthetic_marker_on_composer("claude-code", &claude, marker));
        assert!(synthetic_marker_on_composer("codex", &codex, marker));
        assert!(!synthetic_marker_on_composer("opencode", &codex, marker));
        let picker = ScreenFrame::for_test_with_cursor(
            &format!("Select model\n❯ {marker}\nother"),
            0,
            1,
            2 + marker.len() as u16,
        );
        assert!(!synthetic_marker_on_composer(
            "claude-code",
            &picker,
            marker
        ));
    }

    #[test]
    fn input_sample_wire_contains_only_closed_state_and_immutable_cursor() {
        use kaya_core::agents::observation::screen::{InputState, ScreenActivity};
        let sample = VerifiedScreenSample {
            activity: ScreenActivity::Active,
            age_ms: 2,
            epoch: "e".into(),
            revision: "7".into(),
            input_state: InputState::NonEmpty,
        };
        let input = VerifiedInputSample::from(sample);
        assert_eq!(
            serde_json::to_value(input).unwrap(),
            serde_json::json!({"input_state":"non_empty","age_ms":2,"epoch":"e","revision":"7"})
        );
    }

    #[test]
    fn idle_draft_checkpoint_requires_same_physical_rows_without_cancellation_history() {
        use kaya_core::agents::{
            observation::screen::{InputState, ScreenActivity, ScreenObservation},
            state_registry::{self, AgentRunState},
        };
        use kaya_core::pty::{screen::ScreenSnapshot, screen_frame::ScreenFrame};
        let marker = "g2-0123456789abcdef0123456789abcdef";
        let text = format!("╭────────╮\n│ > {marker} │\n╰────────╯");
        let live = ScreenFrame::for_test_with_cursor(&text, 1, 1, 4 + marker.len() as u16);
        let raw = ScreenSnapshot {
            text: live.text.clone(),
            cursor_row: live.cursor.row,
            cursor_col: live.cursor.col,
            rows: live.rows,
            cols: live.cols,
        };
        let registry = state_registry::new_agent_state_registry();
        state_registry::seed(
            &registry,
            "p",
            "kimi-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        let mut entry = state_registry::entry_snapshot(&registry, "p").unwrap();
        let at = live.captured_at;
        entry.screen_observation = Some(ScreenObservation {
            activity: ScreenActivity::Unknown,
            input_state: InputState::NonEmpty,
            captured_at: at,
            frame_fingerprint: live.frame_fingerprint.clone(),
            resize_generation: 1,
        });
        assert_eq!(entry.observation_captured_at, None);
        assert!(entry.observation_frame_fingerprint.is_none());
        entry.observed_instance_generation = Some("42:1".into());
        entry.screen_writer_epoch = Some("writer-a".into());
        let mut stamp = ScreenCaptureStamp {
            agent_id: entry.agent_id.clone(),
            generation: "42:1".into(),
            writer_registration: "writer-a".into(),
            captured_at: at,
            resize_generation: 1,
            physical_fingerprint: raw.observation_fingerprint(1),
            cursor_hidden: None,
        };
        assert!(physical_draft_frame_matches(
            &entry,
            Some(&stamp),
            &live,
            &raw,
            at
        ));
        assert!(synthetic_marker_on_composer("kimi-code", &live, marker));
        assert!(!physical_draft_frame_matches(&entry, None, &live, &raw, at));
        entry.screen_writer_epoch = Some("wrong-writer".into());
        assert!(!physical_draft_frame_matches(
            &entry,
            Some(&stamp),
            &live,
            &raw,
            at
        ));
        entry.screen_writer_epoch = Some("writer-a".into());
        entry.observed_instance_generation = Some("42:2".into());
        assert!(!physical_draft_frame_matches(
            &entry,
            Some(&stamp),
            &live,
            &raw,
            at
        ));
        entry.observed_instance_generation = Some("42:1".into());
        stamp.physical_fingerprint = "other".into();
        assert!(!physical_draft_frame_matches(
            &entry,
            Some(&stamp),
            &live,
            &raw,
            at
        ));
        stamp.physical_fingerprint = raw.observation_fingerprint(1);
        let changed = ScreenSnapshot {
            cursor_col: raw.cursor_col + 1,
            ..raw
        };
        assert!(!physical_draft_frame_matches(
            &entry,
            Some(&stamp),
            &live,
            &changed,
            at
        ));
        let wire = VerifiedDraftCheckpoint {
            epoch: "e".into(),
            revision: "7".into(),
            age_ms: 2,
            input_state: "non_empty",
            activity: ScreenActivity::Unknown,
            marker: true,
        };
        let json = serde_json::to_value(wire).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"epoch":"e","revision":"7","age_ms":2,"input_state":"non_empty","activity":"unknown","marker":true})
        );
        assert!(!json.to_string().contains(marker));
    }

    #[test]
    fn checkpoint_reason_is_closed_and_distinguishes_same_source_failures() {
        use kaya_core::agents::{
            observation::screen::{InputState, ScreenActivity, ScreenObservation},
            state_registry::{self, AgentRunState},
        };
        use kaya_core::pty::{screen::ScreenSnapshot, screen_frame::ScreenFrame};
        let text = "╭────────╮\n│ > test │\n╰────────╯";
        let live = ScreenFrame::for_test_with_cursor(text, 1, 1, 8);
        let raw = ScreenSnapshot {
            text: live.text.clone(),
            cursor_row: live.cursor.row,
            cursor_col: live.cursor.col,
            rows: live.rows,
            cols: live.cols,
        };
        let registry = state_registry::new_agent_state_registry();
        state_registry::seed(
            &registry,
            "p",
            "kimi-code",
            AgentRunState::Busy,
            String::new(),
            vec![],
            None,
        );
        let mut entry = state_registry::entry_snapshot(&registry, "p").unwrap();
        let at = live.captured_at;
        entry.screen_observation = Some(ScreenObservation {
            activity: ScreenActivity::Unknown,
            input_state: InputState::Unknown,
            captured_at: at,
            frame_fingerprint: live.frame_fingerprint.clone(),
            resize_generation: 1,
        });
        entry.observed_instance_generation = Some("42:1".into());
        entry.screen_writer_epoch = Some("writer-a".into());
        let mut stamp = ScreenCaptureStamp {
            agent_id: entry.agent_id.clone(),
            generation: "42:1".into(),
            writer_registration: "writer-a".into(),
            captured_at: at,
            resize_generation: 1,
            physical_fingerprint: raw.observation_fingerprint(1),
            cursor_hidden: None,
        };
        assert_eq!(
            physical_draft_rejection(&entry, Some(&stamp), &live, &raw, at),
            None
        );
        assert_eq!(
            physical_draft_rejection(&entry, None, &live, &raw, at),
            Some(DraftCheckpointReason::WatcherCaptureMissing)
        );
        assert_eq!(
            physical_draft_rejection(
                &entry,
                Some(&stamp),
                &live,
                &raw,
                at + std::time::Duration::from_millis(1)
            ),
            Some(DraftCheckpointReason::CaptureStampMismatch)
        );
        let mut resized = live.clone();
        resized.resize_generation += 1;
        assert_eq!(
            physical_draft_rejection(&entry, Some(&stamp), &resized, &raw, at),
            Some(DraftCheckpointReason::ResizeMismatch)
        );
        let mut different = live.clone();
        different.frame_fingerprint = "different".into();
        assert_eq!(
            physical_draft_rejection(&entry, Some(&stamp), &different, &raw, at),
            Some(DraftCheckpointReason::RenderFingerprintMismatch)
        );
        stamp.physical_fingerprint = "different".into();
        assert_eq!(
            physical_draft_rejection(&entry, Some(&stamp), &live, &raw, at),
            Some(DraftCheckpointReason::PhysicalRowsMismatch)
        );
        let diagnostic = DraftCheckpointDiagnostic {
            reason: DraftCheckpointReason::PhysicalRowsMismatch,
            checkpoint: None,
            layout: None,
        };
        assert_eq!(
            serde_json::to_value(diagnostic).unwrap(),
            serde_json::json!({"reason":"physical_rows_mismatch","checkpoint":null})
        );
    }

    #[test]
    fn handoff_port_accepts_only_valid_decimal_u16() {
        // 纯解析逻辑不读真实 env:表驱动断言锁共享解析核心 parse_handoff_port
        // —— 与 handoff_port_from_env 同一实现,不再在测试里复制表达式。
        for (raw, expect) in [
            ("4444", Some(4444u16)),
            ("1", Some(1)),
            ("65535", Some(65535)),
            ("0", None),
            ("65536", None),
            ("-1", None),
            (" 4444", None),
            ("4444 ", None),
            ("abc", None),
            ("", None),
        ] {
            assert_eq!(parse_handoff_port(raw), expect, "raw={raw:?}");
        }
    }

    #[test]
    fn handoff_env_var_name_is_pinned_to_plugin_constant() {
        // 环境变量名唯一来源是插件的 PORT_ENV_VAR;此处钉住公开名,上游一旦
        // 改名(漂移)立即在测试里显形,而不是让 supervisor 的交接 env 静默失效。
        assert_eq!(
            tauri_plugin_wdio_webdriver::PORT_ENV_VAR,
            "TAURI_WEBDRIVER_PORT"
        );
        assert_eq!(
            tauri_plugin_wdio_webdriver::PORT_ENV_VAR.len(),
            "TAURI_WEBDRIVER_PORT".len()
        );
    }
}

#[cfg(test)]
mod registration_tests {
    #[test]
    fn identity_profile_comes_from_application_identifier() {
        let gate = super::gate_for_identifier("com.kaya.dev.abc123def456");
        assert_eq!(gate.profile.as_deref(), Some("abc123def456"));
    }
}

#[cfg(test)]
mod wait_checkpoint_tests {
    use super::*;
    use crate::agent_observation_commands::feed::{
        FeedInstance, ObservationEdge, ObservationEdgeKind, ObservationFeedValue,
    };
    use kaya_core::agents::observation::{
        feed::{ObservationFrame, ObservationSourceView},
        screen::{InputState, ScreenActivity, ScreenObservation},
    };
    use kaya_core::agents::state_projection::{
        EvidenceHealth, ProjectedActivity, ProjectionSource,
    };
    use kaya_core::agents::state_registry::{self, AgentRunState};
    use kaya_core::pty::{screen::ScreenSnapshot, screen_frame::ScreenFrame};
    use std::time::Duration;
    const NONCE: &str = "g2w-0123456789abcdef";
    fn candidate() -> VerifiedWaitCheckpoint {
        VerifiedWaitCheckpoint {
            epoch: "e".into(),
            revision: "7".into(),
            screen_age_ms: 2,
            screen_activity: ScreenActivity::Waiting,
            effective_activity: ProjectedActivity::WaitingInput,
            effective_source: Some(ProjectionSource::Screen),
            effective_health: EvidenceHealth::Fresh,
            raw_prompt: true,
        }
    }
    fn row(pane: &str) -> FeedInstance {
        FeedInstance {
            pane_id: pane.into(),
            agent_id: "kimi-code".into(),
            generation: Some("42:1".into()),
            session_id: None,
            automation_scope: None,
            projection: None,
            anchor: None,
            screen_captured_at: None,
            screen_input_state: None,
            screen_capture_stamp: None,
        }
    }
    fn edge(pane: &str) -> ObservationEdge {
        ObservationEdge {
            pane_id: pane.into(),
            agent_id: "kimi-code".into(),
            generation: "42:1".into(),
            writer_registration: "writer".into(),
            native: None,
            kind: ObservationEdgeKind::Waiting,
        }
    }
    #[test]
    fn target_and_source_gate_reject_other_pane_gap_pending_edge_and_stale_watermark() {
        let rows = vec![row("other")];
        assert!(wait_target_row(&rows, "p", "kimi-code").is_none());
        let rows = vec![row("p"), row("p")];
        assert!(wait_target_row(&rows, "p", "kimi-code").is_none());
        let rows = vec![row("p"), row("other")];
        assert_eq!(
            wait_target_row(&rows, "p", "kimi-code").unwrap().pane_id,
            "p"
        );
        let mut frame = ObservationFrame {
            epoch: "e".into(),
            revision: 7,
            value: ObservationFeedValue {
                initialized: true,
                instances: rows,
            },
            edges: vec![],
            gap: false,
        };
        let mut edges = std::collections::VecDeque::new();
        let check = |frame: &_, edges: &_, gap_pending| {
            wait_source_current(
                &candidate(),
                "p",
                ObservationSourceView {
                    frame,
                    pending_edges: edges,
                    gap_pending,
                    source_revision: 0,
                    sampled_source_revision: None,
                },
            )
        };
        assert!(check(&frame, &edges, false));
        assert!(!check(&frame, &edges, true));
        frame.gap = true;
        assert!(!check(&frame, &edges, false));
        frame.gap = false;
        frame.revision = 8;
        assert!(!check(&frame, &edges, false));
        frame.revision = 7;
        edges.push_back(edge("other"));
        assert!(check(&frame, &edges, false));
        edges.push_back(edge("p"));
        assert!(!check(&frame, &edges, false));
    }
    #[test]
    fn raw_nonce_physical_frame_and_screen_age_must_all_match() {
        let text=format!("question\n\n? Choose {NONCE}?\n\n→ [1] First\n[2] Second\n\n↑↓ select  1-2 / ⏎ choose  esc cancel");
        let live = ScreenFrame::for_test_with_cursor(&text, 1, 4, 0);
        let raw = ScreenSnapshot {
            text: live.text.clone(),
            cursor_row: live.cursor.row,
            cursor_col: live.cursor.col,
            rows: live.rows,
            cols: live.cols,
        };
        let registry = state_registry::new_agent_state_registry();
        state_registry::seed(
            &registry,
            "p",
            "kimi-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        let mut entry = state_registry::entry_snapshot(&registry, "p").unwrap();
        let at = live.captured_at;
        entry.observed_instance_generation = Some("42:1".into());
        entry.screen_writer_epoch = Some("writer".into());
        entry.screen_observation = Some(ScreenObservation {
            activity: ScreenActivity::Waiting,
            input_state: InputState::Unknown,
            captured_at: at,
            frame_fingerprint: live.frame_fingerprint.clone(),
            resize_generation: 1,
        });
        let stamp = ScreenCaptureStamp {
            agent_id: "kimi-code".into(),
            generation: "42:1".into(),
            writer_registration: "writer".into(),
            captured_at: at,
            resize_generation: 1,
            physical_fingerprint: raw.observation_fingerprint(1),
            cursor_hidden: None,
        };
        assert!(crate::verify_wait_probe::raw_wait_prompt_matches(
            "kimi-code",
            "input",
            &live,
            NONCE
        ));
        assert!(!crate::verify_wait_probe::raw_wait_prompt_matches(
            "kimi-code",
            "input",
            &live,
            "g2w-fedcba9876543210"
        ));
        assert!(physical_draft_frame_matches(
            &entry,
            Some(&stamp),
            &live,
            &raw,
            at
        ));
        assert!(!physical_draft_frame_matches(&entry, None, &live, &raw, at));
        assert!(screen_sample_from_snapshot(
            &entry,
            at,
            ScreenActivity::Waiting,
            "e",
            7,
            "kimi-code",
            "42:1",
            "writer",
            at + Duration::from_millis(2)
        )
        .is_some());
        assert!(screen_sample_from_snapshot(
            &entry,
            at,
            ScreenActivity::Waiting,
            "e",
            7,
            "kimi-code",
            "42:1",
            "writer",
            at + Duration::from_secs(31)
        )
        .is_none());
        assert!(screen_sample_from_snapshot(
            &entry,
            at,
            ScreenActivity::Waiting,
            "e",
            7,
            "kimi-code",
            "42:1",
            "writer",
            at - Duration::from_millis(1)
        )
        .is_none());
        let mut other = stamp.clone();
        other.writer_registration = "other".into();
        assert!(!physical_draft_frame_matches(
            &entry,
            Some(&other),
            &live,
            &raw,
            at
        ));
    }
    #[test]
    fn wire_has_no_nonce_fingerprint_or_native_identity() {
        let wire = serde_json::to_value(candidate()).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"epoch":"e","revision":"7","screen_age_ms":2,"screen_activity":"waiting","effective_activity":"waiting_input","effective_source":"screen","effective_health":"fresh","raw_prompt":true})
        );
    }
}
