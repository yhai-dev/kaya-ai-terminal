//! 隔离环境专用 G2 负例只读命令；无正文、无输入、无产品权限。
use crate::verify_cold_negative::{parse_process, parse_uint};
use serde::Serialize;
use std::time::Duration;
use tauri::Manager;

fn token(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 128
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}
fn allowed<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> bool {
    crate::isolated_test::in_memory_backend_allowed(&crate::verify_webdriver::gate_for_identifier(
        &app.config().identifier,
    ))
}
#[derive(Serialize)]
pub(crate) struct ShellTruth {
    session_id: String,
    generation: String,
}
#[derive(Serialize)]
pub(crate) struct ColdNegativeProof {
    epoch: String,
    revision: String,
    baseline_revision: String,
    scan_seq: String,
    fence_seq: String,
    source_revision: String,
    sampled_source_revision: String,
    mode_at_scan: &'static str,
    observed: &'static str,
}

/// 独立 shell 身份 + idle truth；JS 在回执后记单调 truth 时间再读取 scan fence。
#[tauri::command]
pub(crate) async fn verify_cold_shell_truth<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    expected_session: String,
) -> Option<ShellTruth> {
    if !allowed(&app) || !token(&tab_id) || !token(&expected_session) {
        return None;
    }
    let task = tauri::async_runtime::spawn_blocking(move || {
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let identity =
            crate::pty_tauri::verify_idle_shell_identity(&pty, &tab_id, &expected_session)?;
        Some(ShellTruth {
            session_id: expected_session,
            generation: format!("{}:{}", identity.pid, identity.started_at),
        })
    });
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .ok()?
        .ok()?
}

/// 与独立 truth 同 shell 进程、同物理 PTY 及真 feed 投影关联。
/// 基线在 truth 前、fence 在 truth 后的时序由调用方单调时钟记录和账本复验。
#[tauri::command]
pub(crate) async fn verify_cold_negative<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_session: String,
    expected_generation: String,
    baseline_epoch: String,
    baseline_revision: String,
    fence_seq: String,
) -> Option<ColdNegativeProof> {
    if !allowed(&app)
        || !["kimi-code", "codex", "claude-code", "opencode"].contains(&agent_id.as_str())
        || ![&tab_id, &expected_session, &baseline_epoch]
            .iter()
            .all(|s| token(s))
    {
        return None;
    }
    let expected_process = parse_process(&expected_generation)?;
    let baseline = parse_uint(&baseline_revision)?;
    let fence = parse_uint(&fence_seq)?;
    let task = tauri::async_runtime::spawn_blocking(move || {
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let before_pty = pty.observation_identity(&tab_id)?;
        if before_pty.session_id != expected_session {
            return None;
        }
        let before =
            crate::pty_tauri::verify_idle_shell_identity(&pty, &tab_id, &expected_session)?;
        if before != expected_process {
            return None;
        }
        let state =
            app.state::<std::sync::Arc<crate::agent_observation_commands::AgentObservationState>>();
        let feed = state.observation_feed();
        let (candidate, revision, present, current_source) =
            crate::interaction_watch_tauri::with_completed_slow_scan(|scan| {
                feed.cold_negative_current(
                    &tab_id,
                    &agent_id,
                    &before_pty,
                    expected_process,
                    &baseline_epoch,
                    baseline,
                    fence,
                    scan,
                )
            })?;
        if !candidate.current_grid_writer(|grid| {
            pty.terminal_writers.observation_writer_epoch(&tab_id, grid)
        }) {
            return None;
        }
        let after = crate::pty_tauri::verify_idle_shell_identity(&pty, &tab_id, &expected_session)?;
        let after_pty = pty.observation_identity(&tab_id)?;
        if before != after
            || before_pty != after_pty
            || !candidate.current_grid_writer(|grid| {
                pty.terminal_writers.observation_writer_epoch(&tab_id, grid)
            })
        {
            return None;
        }
        Some(ColdNegativeProof {
            epoch: baseline_epoch,
            revision: revision.to_string(),
            baseline_revision,
            scan_seq: candidate.scan_seq.to_string(),
            fence_seq,
            source_revision: candidate.source_revision.to_string(),
            sampled_source_revision: current_source.to_string(),
            mode_at_scan: "slow",
            observed: if present { "present" } else { "absent" },
        })
    });
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .ok()?
        .ok()?
}
