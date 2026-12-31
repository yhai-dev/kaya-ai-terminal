//! 任务队列感知底座(2026-10-10,spec §4.2-①):`task_repo_digest` 命令壳
//! —— pane → OSC 7 跟踪的 cwd(TerminalHistoryEntry.cwd,set_tab_cwd 的
//! 唯一写入点)→ kaya-core repo_digest 采集。实现全在 kaya-core,本模块
//! 只做 cwd 解析与审计记账(只记 pane_id 与字节数,不记内容)。

use kaya_core::pty::TerminalHistoryStore;
use kaya_core::repo_digest::RepoDigest;

#[tauri::command]
pub async fn task_repo_digest(
    pane_id: String,
    store: tauri::State<'_, TerminalHistoryStore>,
) -> Result<RepoDigest, String> {
    // pane 未知 / 尚未上报过 cwd → Unavailable 占位,不阻断回合(spec:
    // 「非仓库/无 git 二进制/超时 → 占位」同款 fail-open 姿态)。
    let cwd = kaya_core::pty::get_history_entry(&store, &pane_id)
        .and_then(|entry| entry.lock().ok().and_then(|e| e.cwd().map(str::to_string)));
    let Some(cwd) = cwd else {
        return Ok(RepoDigest::Unavailable);
    };
    let digest = kaya_core::repo_digest::collect_repo_digest(&cwd).await;
    // 审计口径(spec §9):只记采集了哪个 pane、产出字节数,不记内容。
    let bytes = match &digest {
        RepoDigest::Ok { digest, .. } => digest.len(),
        _ => 0,
    };
    let kind = match &digest {
        RepoDigest::Ok { .. } => "ok",
        RepoDigest::NotARepo => "not_a_repo",
        RepoDigest::Unavailable => "unavailable",
    };
    let _ = kaya_core::app_log::io::append_line(
        "repo_digest",
        "info",
        serde_json::json!({ "pane_id": pane_id, "kind": kind, "bytes": bytes }),
    )
    .await;
    Ok(digest)
}
