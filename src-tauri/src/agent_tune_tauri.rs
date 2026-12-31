// Agent 优化配置(Agent Tune,2026-10-14)的 Tauri 命令壳。
// 全部读-改-写 / 冲突语义 / 脚本安装在 `kaya_core::agents::tune`
// (Tauri-free,.tempdir 可测);这里只做三件事:
//   1. config_base / kaya_home 的真实路径解析(env 语义集中在壳层,
//      kaya-core 不读环境变量);
//   2. apply / unapply 成功后的 app_log 零内容审计(只记事件名 +
//      agent_id,不带任何配置内容);
//   3. IPC wire 形状(camelCase 顶层参数 / snake_case 响应字段)。
//
// config_base 语义与 agent_config.rs 的模型配置读写**同一来源**
// (`agents::config::agent_home`):claude-code / opencode → $HOME;
// kimi-code → 配置目录本体(非空 KIMI_CODE_HOME 或 ~/.kimi-code,官方:
// 配置文件是 `$KIMI_CODE_HOME/config.toml`);codex → CODEX_HOME 或
// ~/.codex(配置目录本身)。kaya_home 走 `data_root::kaya_root`($HOME/.kaya,
// HOME 缺失返回 None → 这里转 Err,绝不退回 CWD 相对路径)。
//
// 权限:后端命令,不需要 capabilities/default.json 新增条目(与全部
// 既有 LLM / agents 命令一致 —— 5 条 permission tripwire 不破)。

use std::path::PathBuf;

use kaya_core::agents::config::agent_home;
use kaya_core::agents::tune::{self, TuneStatus};

/// 解析 (config_base, kaya_home);未知 agent_id → Err(与 tune 内部
/// 同一拒绝文案,壳层先拒可以不进 spawn_blocking 热路径之外的歧义)。
fn resolve_paths(agent_id: &str) -> Result<(PathBuf, PathBuf), String> {
    if !tune::tune_supported(agent_id) {
        return Err(format!(
            "不支持的 agent: {agent_id}(支持: claude-code / kimi-code / opencode / codex)"
        ));
    }
    let config_base = agent_home(agent_id)?;
    let kaya_home = kaya_core::data_root::kaya_root().ok_or_else(|| {
        "$HOME (nor %USERPROFILE%) is not set; cannot resolve kaya data root".to_string()
    })?;
    Ok((config_base, kaya_home))
}

/// 零内容审计(apply / unapply 成功路径):事件名 + agent_id,不带配置值。
async fn log_tune_event(agent_id: &str, event: &str) {
    let _ = kaya_core::app_log::io::append_line(
        "agents",
        "info",
        serde_json::json!({ "event": format!("{event}:{agent_id}") }),
    )
    .await;
}

#[tauri::command]
pub async fn agents_tune_get(agent_id: String) -> Result<TuneStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let (config_base, kaya_home) = resolve_paths(&agent_id)?;
        tune::tune_inspect(&agent_id, &config_base, &kaya_home)
    })
    .await
    .map_err(|e| format!("agents_tune_get join error: {e}"))?
}

#[tauri::command]
pub async fn agents_tune_apply(agent_id: String) -> Result<TuneStatus, String> {
    let id = agent_id.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let (config_base, kaya_home) = resolve_paths(&id)?;
        tune::tune_apply(&id, &config_base, &kaya_home)
    })
    .await
    .map_err(|e| format!("agents_tune_apply join error: {e}"))?;
    if result.is_ok() {
        log_tune_event(&agent_id, "agent_tune_applied").await;
    }
    result
}

#[tauri::command]
pub async fn agents_tune_unapply(agent_id: String) -> Result<TuneStatus, String> {
    let id = agent_id.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let (config_base, kaya_home) = resolve_paths(&id)?;
        tune::tune_unapply(&id, &config_base, &kaya_home)
    })
    .await
    .map_err(|e| format!("agents_tune_unapply join error: {e}"))?;
    if result.is_ok() {
        log_tune_event(&agent_id, "agent_tune_unapplied").await;
    }
    result
}

/// 2026-10-21(kimi statusline 交还官方,方案 A):boot 存量迁移 ——
/// 旧版 kaya 写入的 kimi `[status_line].command` 自动摘除(幂等;用户
/// 自定义 command 不动),官方内建 footer 恢复。spawn 异步、不阻塞启动;
/// 失败只 warn(下一 boot 自然重试)。只读路径(`agents_tune_get` →
/// `tune_inspect`)不经过这里 —— 「只读路径零写副作用」纪律。
///
/// Windows 不挂(调用点 cfg 门):脚本类条目 Windows 从未写入,无存量
/// 可迁;「macOS 配置经云同步落到 Windows 的残留条目无害降级」口径不变
/// (见 kaya-core `agents::tune` 模块头)。
#[cfg(not(windows))]
pub(crate) fn spawn_kimi_statusline_migration() {
    tauri::async_runtime::spawn(async move {
        let result = tokio::task::spawn_blocking(|| {
            let config_base = agent_home("kimi-code")?;
            tune::migrate_kimi_statusline(&config_base)
        })
        .await;
        match result {
            // 无可迁移(多数人):静默
            Ok(Ok(false)) => {}
            Ok(Ok(true)) => {
                log_tune_event("kimi-code", "kimi_statusline_migrated").await;
            }
            Ok(Err(e)) => {
                // Err 串可能携带配置源文本(toml parse error 的 Display 含
                // 出错行)与路径细节,日志只记固定错误类别(2026-10-21 review)。
                let category = if e.starts_with("parse ") {
                    "parse"
                } else if e.starts_with("read ") {
                    "read"
                } else if e.starts_with("serialize:") {
                    "serialize"
                } else {
                    "io"
                };
                let _ = kaya_core::app_log::io::append_line(
                    "agents",
                    "warn",
                    serde_json::json!({
                        "event": "kimi_statusline_migration_failed:kimi-code",
                        "error": category,
                    }),
                )
                .await;
            }
            Err(e) => {
                let _ = kaya_core::app_log::io::append_line(
                    "agents",
                    "warn",
                    serde_json::json!({
                        "event": "kimi_statusline_migration_failed:kimi-code",
                        "error": if e.is_panic() { "panic" } else { "join" },
                    }),
                )
                .await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaya_core::agents::tune::{TuneItem, TuneItemStatus};

    /// TuneStatus 的 serde 往返 + wire 形状 tripwire:字段 snake_case、
    /// 状态枚举 snake_case(前端 TS 镜像消费,漂移即失败)。
    #[test]
    fn tune_status_serde_roundtrip_snake_case() {
        let status = TuneStatus {
            agent_id: "claude-code".to_string(),
            overall: "partial".to_string(),
            items: vec![
                TuneItem {
                    key: "statusline".to_string(),
                    status: TuneItemStatus::Applied,
                    detail: None,
                },
                TuneItem {
                    key: "hooks".to_string(),
                    status: TuneItemStatus::Conflict,
                    detail: Some("user_defined".to_string()),
                },
                TuneItem {
                    key: "notify".to_string(),
                    status: TuneItemStatus::Unsupported,
                    detail: Some("windows_unsupported".to_string()),
                },
            ],
        };
        let v = serde_json::to_value(&status).unwrap();
        assert_eq!(v["agent_id"], "claude-code");
        assert_eq!(v["items"][0]["status"], "applied");
        assert_eq!(v["items"][1]["status"], "conflict");
        assert_eq!(v["items"][2]["status"], "unsupported");
        assert!(
            v["items"][1]["detail"] == "user_defined",
            "detail 应序列化: {v}"
        );
        let back: TuneStatus = serde_json::from_value(v).unwrap();
        assert_eq!(back.overall, "partial");
        assert_eq!(back.items.len(), 3);
        assert_eq!(back.items[1].status, TuneItemStatus::Conflict);
        assert_eq!(back.items[2].detail.as_deref(), Some("windows_unsupported"));
    }

    #[test]
    fn resolve_paths_rejects_unknown_agent() {
        let err = resolve_paths("unknown-agent").unwrap_err();
        assert!(err.contains("不支持"), "{err}");
    }

    /// config_base 解析语义(无 env 覆盖时):claude-code / opencode →
    /// $HOME;kimi-code → $HOME/.kimi-code(配置目录本体);codex →
    /// $HOME/.codex(配置目录本身)。
    /// HOME_LOCK 串行化 HOME 变更(并行测试共享进程环境)。
    ///
    /// 不在本测试设置 KIMI_CODE_HOME / CODEX_HOME:src-tauri 测试套件里
    /// agent_model_sync 的 fixture 断言这两个变量**未设**(不持锁),并发
    /// 设置会撞车(2026-10-14 实测一次失败);覆盖语义改在 kaya-core
    /// `agents::config` 的 agent_home 测试里经 ENV_LOCK 覆盖。这里对设了
    /// 覆盖变量的环境跳过对应断言(与本仓库「测试环境不设这两个变量」的
    /// 既定约定兼容)。
    #[test]
    fn resolve_paths_home_semantics_match_agent_config() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let home = std::env::var("HOME").unwrap();

        let (base, kaya) = resolve_paths("claude-code").unwrap();
        assert_eq!(base, PathBuf::from(&home));
        assert_eq!(kaya, PathBuf::from(&home).join(".kaya"));
        assert_eq!(resolve_paths("opencode").unwrap().0, PathBuf::from(&home));
        if std::env::var_os("KIMI_CODE_HOME").is_none() {
            assert_eq!(
                resolve_paths("kimi-code").unwrap().0,
                PathBuf::from(&home).join(".kimi-code"),
                "kimi-code 的 config_base 是配置目录本体"
            );
        }
        if std::env::var_os("CODEX_HOME").is_none() {
            assert_eq!(
                resolve_paths("codex").unwrap().0,
                PathBuf::from(&home).join(".codex"),
                "codex 的 config_base 是配置目录本身"
            );
        }
    }

    // —— IPC 级 wire 测试(照 agents_tauri::overrides_ipc_tests 模式)——
    // 1. camelCase 顶层参数(agentId)必须被接受(Tauri 2 默认映射的
    //    回归锁;若将来显式改 rename_all,前端 wrapper 必须同步改);
    // 2. snake_case 键(agent_id)必须 reject;
    // 3. 响应字段 snake_case,无 camelCase 泄漏。
    fn tune_ipc_app() -> tauri::App<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .invoke_handler(tauri::generate_handler![
                agents_tune_get,
                agents_tune_apply,
                agents_tune_unapply,
            ])
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("build mock app")
    }

    fn ipc_request(cmd: &str, body: serde_json::Value) -> tauri::webview::InvokeRequest {
        tauri::webview::InvokeRequest {
            cmd: cmd.to_string(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            // Windows 上协议 URL 是 http://tauri.localhost,硬编码 tauri://
            // 会被判 remote origin(同 agents_tauri / pty_tauri 既有处理)。
            url: if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
            .parse()
            .unwrap(),
            body: tauri::ipc::InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.to_string(),
        }
    }

    #[test]
    fn tune_commands_over_real_ipc_camel_case() {
        // HOME_LOCK + HomeGuard:apply 写 ~/.claude / ~/.kaya 前先把 HOME
        // 切到 tempdir,不碰真实用户目录。
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        // 2026-10-15 round-3(agent-126 #2):与 agent_model_sync fixture
        // 同口径 —— HomeGuard 只改 HOME,环境覆盖(KIMI_CODE_HOME /
        // CODEX_HOME / CLAUDE_CONFIG_DIR)仍会让 config_home 指向真实
        // 配置目录;这里直接失败而不是静默写用户目录。
        assert!(
            std::env::var_os("KIMI_CODE_HOME").is_none()
                && std::env::var_os("CODEX_HOME").is_none()
                && std::env::var_os("CLAUDE_CONFIG_DIR").is_none(),
            "tests inject home; unset KIMI_CODE_HOME / CODEX_HOME / CLAUDE_CONFIG_DIR first"
        );
        let app = tune_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");

        // apply(camelCase 参数)→ Ok,响应 snake_case 且全 applied
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agents_tune_apply",
                serde_json::json!({ "agentId": "claude-code" }),
            ),
        );
        let status = res
            .expect("camelCase body 必须被接受")
            .deserialize::<serde_json::Value>()
            .expect("apply payload is json");
        assert_eq!(status["agent_id"], "claude-code", "{status}");
        assert!(status.get("agentId").is_none(), "camelCase leak: {status}");
        if cfg!(windows) {
            // Windows:脚本类条目 unsupported、apply 跳过(AGENTS 约定),逐项
            // 按 key 精确验证,不依赖 items 顺序;autocompact 仍真实写盘。
            let item = |key: &str| -> &serde_json::Value {
                status["items"]
                    .as_array()
                    .expect("items is array")
                    .iter()
                    .find(|item| item["key"] == key)
                    .unwrap_or_else(|| panic!("item {key} 必须存在: {status}"))
            };
            assert_eq!(item("statusline")["status"], "unsupported", "{status}");
            assert_eq!(item("autocompact")["status"], "applied", "{status}");
            assert_eq!(status["overall"], "partial", "{status}");
        } else {
            assert_eq!(status["overall"], "applied", "{status}");
            // 配置真实写盘(HOME 已切 tempdir)
            let home = std::env::var("HOME").unwrap();
            let settings = std::path::Path::new(&home).join(".claude/settings.json");
            let text = std::fs::read_to_string(&settings).unwrap();
            assert!(text.contains("agent-tune/claude-statusline.sh"), "{text}");
        }

        // get(同样 camelCase)→ 与 apply 结果一致
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agents_tune_get",
                serde_json::json!({ "agentId": "claude-code" }),
            ),
        );
        assert!(res.is_ok(), "get over IPC: {res:?}");

        // snake_case 参数必须 reject(默认 camelCase 映射回归锁)
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agents_tune_get",
                serde_json::json!({ "agent_id": "claude-code" }),
            ),
        );
        assert!(res.is_err(), "snake_case body 必须被拒绝");

        // unapply → Ok
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agents_tune_unapply",
                serde_json::json!({ "agentId": "claude-code" }),
            ),
        );
        assert!(res.is_ok(), "unapply over IPC: {res:?}");

        // 未知 agent → Err
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request("agents_tune_get", serde_json::json!({ "agentId": "nope" })),
        );
        assert!(res.is_err(), "未知 agent 必须拒绝");
    }
}
